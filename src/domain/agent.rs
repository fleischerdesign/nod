//! Per-agent credential domain model (H1).
//!
//! Pure validation, token formatting/hashing and registry transitions live
//! here. Random token bytes are produced by the infrastructure adapter; the
//! domain only formats and verifies them.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::domain::errors::NodError;
use crate::domain::time::Timestamp;

/// Current credential store document version.
pub const AGENT_STORE_VERSION: u32 = 1;
/// Number of random bytes in a token payload.
pub const TOKEN_RANDOM_BYTES: usize = 32;

/// Whether `name` is a valid agent identifier (`[a-z0-9][a-z0-9._-]{0,63}`).
pub fn is_valid_agent_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    if name.len() > 64 {
        return false;
    }
    chars.all(|character| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '.' | '_' | '-')
    })
}

/// Formats a token from its credential id and random payload bytes.
pub fn format_token(id: Uuid, random: &[u8]) -> String {
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
    format!("nod_{id}_{payload}")
}

/// Parses the credential id prefix from a token, when the shape is valid.
pub fn token_id(token: &str) -> Option<Uuid> {
    let rest = token.strip_prefix("nod_")?;
    let (id, payload) = rest.split_once('_')?;
    if payload.is_empty() {
        return None;
    }
    Uuid::parse_str(id).ok()
}

/// SHA-256 digest of a plaintext token, stored on disk instead of the token.
pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(7 + digest.len() * 2);
    hex.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Constant-time comparison of two byte slices of equal length.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Verifies a plaintext token against a stored hash.
pub fn verify_token_hash(token: &str, stored_hash: &str) -> bool {
    let candidate = hash_token(token);
    constant_time_eq(candidate.as_bytes(), stored_hash.as_bytes())
}

/// One stored agent credential (the plaintext token is never persisted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentCredential {
    /// Stable credential identifier; also embedded in the token prefix.
    pub id: Uuid,
    /// Agent name; unique among active credentials.
    pub agent: String,
    /// Optional OS user binding.
    #[serde(default)]
    pub owner_user: Option<String>,
    /// SHA-256 hash of the token.
    pub token_hash: String,
    /// When the credential/token was issued.
    pub created_at: Timestamp,
    /// When the credential was revoked, if it was.
    #[serde(default)]
    pub revoked_at: Option<Timestamp>,
}

impl AgentCredential {
    /// Metadata safe to list without exposing the token hash.
    pub fn metadata(&self) -> AgentCredentialMetadata {
        AgentCredentialMetadata {
            id: self.id,
            agent: self.agent.clone(),
            owner_user: self.owner_user.clone(),
            created_at: self.created_at,
            revoked_at: self.revoked_at,
        }
    }

    /// Whether this credential is currently active.
    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

/// Public metadata for one credential (never includes token or token hash).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentCredentialMetadata {
    /// Credential id.
    pub id: Uuid,
    /// Agent name.
    pub agent: String,
    /// Optional OS user binding.
    #[serde(default)]
    pub owner_user: Option<String>,
    /// Creation time.
    pub created_at: Timestamp,
    /// Revocation time, when revoked.
    #[serde(default)]
    pub revoked_at: Option<Timestamp>,
}

/// A newly issued credential with its one-time plaintext token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IssuedAgentCredential {
    /// Credential metadata.
    #[serde(flatten)]
    pub credential: AgentCredentialMetadata,
    /// Plaintext token; shown once and never stored.
    pub token: String,
}

impl IssuedAgentCredential {
    /// Builds the one-time issue result.
    pub fn new(credential: &AgentCredential, token: String) -> Self {
        Self {
            credential: credential.metadata(),
            token,
        }
    }
}

/// Failure resolving an agent token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAuthError {
    /// Token is unknown, malformed or revoked.
    InvalidToken,
    /// Credential is bound to another OS user.
    OwnerMismatch {
        /// Agent name.
        agent: String,
        /// User the credential is bound to.
        owner: String,
        /// User presenting the token.
        actual: String,
    },
}

impl AgentAuthError {
    /// Stable auth error code.
    pub fn code(&self) -> &'static str {
        match self {
            AgentAuthError::InvalidToken => "auth.invalid_token",
            AgentAuthError::OwnerMismatch { .. } => "auth.owner_mismatch",
        }
    }
}

impl fmt::Display for AgentAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentAuthError::InvalidToken => write!(f, "agent token is invalid or revoked"),
            AgentAuthError::OwnerMismatch {
                agent,
                owner,
                actual,
            } => write!(
                f,
                "agent '{agent}' is bound to user '{owner}', not '{actual}'"
            ),
        }
    }
}

impl std::error::Error for AgentAuthError {}

/// Pure registry logic over the persisted credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRegistry {
    /// All credentials, active and revoked, in insertion order.
    #[serde(default)]
    pub credentials: Vec<AgentCredential>,
}

impl AgentRegistry {
    /// Validates a new credential's name and owner binding.
    pub fn validate_issue(agent: &str, owner_user: Option<&str>) -> Result<(), NodError> {
        if !is_valid_agent_name(agent) {
            return Err(NodError::config(format!(
                "invalid agent name '{agent}': expected [a-z0-9][a-z0-9._-]{{0,63}}"
            )));
        }
        if let Some(owner) = owner_user {
            if owner.trim().is_empty() || owner.contains('\0') {
                return Err(NodError::config("agent owner_user must not be empty"));
            }
        }
        Ok(())
    }

    /// Adds a new active credential. Active agent names must be unique.
    pub fn add(
        &mut self,
        agent: &str,
        owner_user: Option<String>,
        token_hash: String,
        now: Timestamp,
        id: Uuid,
    ) -> Result<AgentCredential, NodError> {
        Self::validate_issue(agent, owner_user.as_deref())?;
        if self
            .credentials
            .iter()
            .any(|credential| credential.is_active() && credential.agent == agent)
        {
            return Err(NodError::config(format!(
                "agent '{agent}' already has an active credential"
            )));
        }
        if self
            .credentials
            .iter()
            .any(|credential| credential.id == id)
        {
            return Err(NodError::config(format!(
                "credential id '{id}' already exists"
            )));
        }
        let credential = AgentCredential {
            id,
            agent: agent.to_string(),
            owner_user,
            token_hash,
            created_at: now,
            revoked_at: None,
        };
        self.credentials.push(credential.clone());
        Ok(credential)
    }

    /// Finds an active credential by name or id.
    pub fn find_active(&self, identifier: &str) -> Option<&AgentCredential> {
        let id = Uuid::parse_str(identifier).ok();
        self.credentials.iter().find(|credential| {
            credential.is_active() && (credential.agent == identifier || id == Some(credential.id))
        })
    }

    /// Revokes an active credential by name or id.
    pub fn revoke(
        &mut self,
        identifier: &str,
        now: Timestamp,
    ) -> Result<AgentCredential, NodError> {
        let id = Uuid::parse_str(identifier).ok();
        let credential = self
            .credentials
            .iter_mut()
            .find(|credential| {
                credential.is_active()
                    && (credential.agent == identifier || id == Some(credential.id))
            })
            .ok_or_else(|| NodError::config(format!("no active agent '{identifier}'")))?;
        credential.revoked_at = Some(now);
        Ok(credential.clone())
    }

    /// Rotates an active credential's token in place (old token invalid immediately).
    pub fn rotate(
        &mut self,
        agent: &str,
        token_hash: String,
        now: Timestamp,
    ) -> Result<AgentCredential, NodError> {
        let credential = self
            .credentials
            .iter_mut()
            .find(|credential| credential.is_active() && credential.agent == agent)
            .ok_or_else(|| NodError::config(format!("no active agent '{agent}'")))?;
        credential.token_hash = token_hash;
        credential.created_at = now;
        Ok(credential.clone())
    }

    /// Resolves a plaintext token to an active credential.
    pub fn resolve_token(&self, token: &str) -> Result<AgentCredential, AgentAuthError> {
        if token_id(token).is_none() {
            return Err(AgentAuthError::InvalidToken);
        }
        let matched = self
            .credentials
            .iter()
            .find(|credential| verify_token_hash(token, &credential.token_hash));
        match matched {
            Some(credential) if credential.is_active() => Ok(credential.clone()),
            _ => Err(AgentAuthError::InvalidToken),
        }
    }

    /// Validates the OS user binding for a resolved credential.
    pub fn check_owner(credential: &AgentCredential, user: &str) -> Result<(), AgentAuthError> {
        if let Some(owner) = &credential.owner_user {
            if owner != user {
                return Err(AgentAuthError::OwnerMismatch {
                    agent: credential.agent.clone(),
                    owner: owner.clone(),
                    actual: user.to_string(),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::time::from_unix_secs;

    #[test]
    fn agent_names_are_validated_strictly() {
        for name in ["a", "ci-worker", "agent_1.2", "0abc", &"a".repeat(64)] {
            assert!(is_valid_agent_name(name), "{name}");
        }
        for name in ["", "A", "-bad", ".bad", "bad name", "a/b", &"a".repeat(65)] {
            assert!(!is_valid_agent_name(name), "{name}");
        }
    }

    #[test]
    fn token_format_hash_and_verification_round_trip() {
        let id = Uuid::new_v4();
        let bytes = [7u8; TOKEN_RANDOM_BYTES];
        let token = format_token(id, &bytes);
        assert!(token.starts_with(&format!("nod_{id}_")));
        assert_eq!(token_id(&token), Some(id));
        assert!(token_id("not-a-token").is_none());
        let hash = hash_token(&token);
        assert!(hash.starts_with("sha256:"));
        assert_eq!(hash.len(), 7 + 64);
        assert!(verify_token_hash(&token, &hash));
        assert!(!verify_token_hash("nod_other", &hash));
        assert!(!hash.contains(&token));
    }

    #[test]
    fn registry_add_revoke_rotate_and_resolve() {
        let now = from_unix_secs(1_700_000_000);
        let mut registry = AgentRegistry::default();
        let id = Uuid::new_v4();
        let token = format_token(id, &[1u8; TOKEN_RANDOM_BYTES]);
        let credential = registry
            .add("ci", Some("philipp".into()), hash_token(&token), now, id)
            .unwrap();
        assert_eq!(credential.agent, "ci");
        assert_eq!(registry.resolve_token(&token).unwrap().id, id);
        assert!(registry
            .add("ci", None, hash_token("nod_x"), now, Uuid::new_v4())
            .is_err());

        let new_token = format_token(id, &[2u8; TOKEN_RANDOM_BYTES]);
        registry.rotate("ci", hash_token(&new_token), now).unwrap();
        assert_eq!(
            registry.resolve_token(&token),
            Err(AgentAuthError::InvalidToken)
        );
        assert_eq!(registry.resolve_token(&new_token).unwrap().id, id);

        registry.revoke("ci", now).unwrap();
        assert_eq!(
            registry.resolve_token(&new_token),
            Err(AgentAuthError::InvalidToken)
        );
        assert!(registry.revoke("ci", now).is_err());
    }

    #[test]
    fn owner_binding_is_checked_against_the_os_user() {
        let credential = AgentCredential {
            id: Uuid::new_v4(),
            agent: "ci".into(),
            owner_user: Some("philipp".into()),
            token_hash: hash_token("nod_x"),
            created_at: from_unix_secs(1),
            revoked_at: None,
        };
        assert!(AgentRegistry::check_owner(&credential, "philipp").is_ok());
        let error = AgentRegistry::check_owner(&credential, "other").unwrap_err();
        assert_eq!(error.code(), "auth.owner_mismatch");
        assert!(error.to_string().contains("philipp"));
    }
}
