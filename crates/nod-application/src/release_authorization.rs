//! Customer-held release authorization service bound into the target pull
//! runtime (ADR-091).

use std::collections::BTreeSet;
use std::sync::Arc;

use nod_domain::errors::NodError;
use nod_domain::node_config::{AuthorityKind, NodeConfig};
use nod_domain::permit::GitOpsPermit;
use nod_domain::ports::release_authorization::ReleaseAuthorizationStatePort;
use nod_domain::release_authorization::{
    AuthorizationError, AuthorizationKeyId, AuthorizationPolicy, ReleaseAuthorizationState,
};
use nod_domain::time::{now, Timestamp};

/// Target-side persistence and policy helpers for customer-held release
/// authorizations.
#[derive(Clone)]
pub struct ReleaseAuthorizationService {
    store: Arc<dyn ReleaseAuthorizationStatePort>,
    target_host: String,
}

impl std::fmt::Debug for ReleaseAuthorizationService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReleaseAuthorizationService")
            .field("target_host", &self.target_host)
            .finish_non_exhaustive()
    }
}

impl ReleaseAuthorizationService {
    /// Builds the service over a private state port and local target host.
    pub fn new(
        store: Arc<dyn ReleaseAuthorizationStatePort>,
        target_host: impl Into<String>,
    ) -> Self {
        Self {
            store,
            target_host: target_host.into(),
        }
    }

    /// The underlying state port.
    pub fn store(&self) -> Arc<dyn ReleaseAuthorizationStatePort> {
        self.store.clone()
    }

    /// Target host binding.
    pub fn target_host(&self) -> &str {
        &self.target_host
    }

    /// Loads and validates the private authorization state, creating an empty
    /// state when the file is absent.
    pub async fn load_state(&self) -> Result<ReleaseAuthorizationState, NodError> {
        let state = match self.store.load().await? {
            Some(state) => state,
            None => ReleaseAuthorizationState::new(self.target_host.clone(), now()),
        };
        if state.target_host != self.target_host {
            return Err(AuthorizationError::StateInvalid(format!(
                "release authorization state is bound to `{}`, not `{}`",
                state.target_host, self.target_host
            ))
            .into());
        }
        state.validate().map_err(NodError::authorization)?;
        Ok(state)
    }

    /// Validates and atomically saves state.
    pub async fn save_state(&self, state: &ReleaseAuthorizationState) -> Result<(), NodError> {
        state.validate().map_err(NodError::authorization)?;
        self.store.save(state).await
    }

    /// Builds the local verification policy from validated node config and
    /// expected tenant/trust-domain bindings.
    pub fn policy_for_config(
        config: &NodeConfig,
        tenant: Option<String>,
        trust_domain: Option<String>,
    ) -> Result<AuthorizationPolicy, NodError> {
        let authority = config
            .authority
            .as_ref()
            .filter(|authority| authority.kind == AuthorityKind::CustomerHeld)
            .ok_or_else(|| {
                NodError::config(
                    "customer-held authorization policy requires authority.kind = customer_held",
                )
            })?;
        let keys = authority
            .authorization_key_ids()?
            .into_iter()
            .map(AuthorizationKeyId::new)
            .collect();
        Ok(AuthorizationPolicy {
            keys,
            max_validity_days: authority.max_validity_days_effective(),
            tenant,
            trust_domain,
        })
    }

    /// Prunes leftover queued authorizations whose permit is no longer pending.
    pub async fn prune_queued(
        &self,
        pending_permit_ids: &BTreeSet<String>,
    ) -> Result<(), NodError> {
        let mut state = self.load_state().await?;
        if state.prune_queued(pending_permit_ids, now()) {
            self.save_state(&state).await?;
        }
        Ok(())
    }

    /// Re-attaches a queued authorization document to a stored stripped permit.
    pub async fn attach_authorization(
        &self,
        permit: &GitOpsPermit,
    ) -> Result<GitOpsPermit, NodError> {
        if permit.release_authorization.is_some() {
            return Ok(permit.clone());
        }
        let state = self.load_state().await?;
        let Some(entry) = state.queued_for(&permit.permit_id) else {
            return Ok(permit.clone());
        };
        let mut rehydrated = permit.clone();
        rehydrated.release_authorization = Some(entry.authorization.clone());
        Ok(rehydrated)
    }

    /// Removes a completed permit's queued authorization.
    pub async fn remove_queued(&self, permit_id: &str, at: Timestamp) -> Result<(), NodError> {
        let mut state = self.load_state().await?;
        if state.remove_queued(permit_id, at) {
            self.save_state(&state).await?;
        }
        Ok(())
    }
}

/// Removes the embedded authorization field from a permit before it is
/// persisted in `pull-permits.json` (the document lives in
/// `release-authorizations.json` queued entries).
pub fn strip_authorization(permit: &GitOpsPermit) -> GitOpsPermit {
    let mut stripped = permit.clone();
    stripped.release_authorization = None;
    stripped
}
