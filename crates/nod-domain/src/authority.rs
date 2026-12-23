//! Desired-state authority, epoch and lease state machine.
//!
//! Pure domain logic: signed updates are verified by callers against trust
//! anchors before reaching these transitions. The state rejects stale epochs,
//! stale versions, conflicting lease holders and unauthorized lease holders.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::errors::NodError;
use crate::identity::NodeId;
use crate::time::Timestamp;

/// Maximum accepted desired-state revision string length.
pub const MAX_REVISION_LEN: usize = 256;
/// Maximum accepted desired-state digest length.
pub const MAX_DIGEST_LEN: usize = 256;

/// One accepted desired-state revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredStateRecord {
    /// Monotonic desired-state version.
    pub version: u64,
    /// Authority epoch under which the revision was accepted.
    pub authority_epoch: u64,
    /// Caller revision label.
    pub revision: String,
    /// Canonical digest of the desired-state document.
    pub digest: String,
    /// Signer that submitted the revision.
    pub signer: NodeId,
    /// Acceptance time.
    pub updated_at: Timestamp,
}

/// Active desired-state writer lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredStateLease {
    /// Lease identifier.
    pub lease_id: String,
    /// Authority epoch the lease belongs to.
    pub authority_epoch: u64,
    /// Node id of the lease holder.
    pub holder: NodeId,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Signer (authority anchor) that issued the renewal.
    pub signer: NodeId,
}

impl DesiredStateLease {
    /// Whether the lease is still active at `now`.
    pub fn is_active(&self, now: Timestamp) -> bool {
        self.expires_at > now
    }
}

/// Verified desired-state update intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredStateIntent {
    /// Monotonic version.
    pub version: u64,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Tenant binding, when present.
    pub tenant: Option<String>,
    /// Trust-domain binding, when present.
    pub trust_domain: Option<String>,
    /// Revision label.
    pub revision: String,
    /// Canonical digest of the desired-state document.
    pub digest: String,
    /// Signer node id.
    pub signer: NodeId,
}

/// Verified lease renewal intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRenewIntent {
    /// Lease identifier.
    pub lease_id: String,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Lease holder.
    pub holder: NodeId,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Signer node id.
    pub signer: NodeId,
}

/// Verified lease revocation intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRevokeIntent {
    /// Lease identifier.
    pub lease_id: String,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Revocation reason.
    pub reason: String,
    /// Signer node id.
    pub signer: NodeId,
}

/// Errors from authority/epoch/lease transitions.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuthorityError {
    /// The provided authority epoch is older than the accepted epoch.
    #[error("stale authority epoch {provided} (accepted {current})")]
    StaleEpoch {
        /// Current accepted epoch.
        current: u64,
        /// Provided epoch.
        provided: u64,
    },
    /// The desired-state version is not newer than the accepted version.
    #[error("stale desired-state version {provided} (accepted {current})")]
    StaleVersion {
        /// Current accepted version.
        current: u64,
        /// Provided version.
        provided: u64,
    },
    /// Another lease holder currently owns the desired-state lease.
    #[error("desired-state lease is held by {holder}")]
    LeaseConflict {
        /// Current holder.
        holder: NodeId,
    },
    /// No matching lease exists.
    #[error("desired-state lease `{0}` was not found")]
    LeaseNotFound(String),
    /// Tenant binding mismatch.
    #[error("authority tenant mismatch")]
    WrongTenant,
    /// Trust-domain binding mismatch.
    #[error("authority trust-domain mismatch")]
    WrongTrustDomain,
    /// The signer is not authorized for this authority operation.
    #[error("authority signer is not authorized")]
    Unauthorized,
    /// Invalid input value.
    #[error("invalid authority input: {0}")]
    InvalidInput(String),
}

impl From<AuthorityError> for NodError {
    fn from(error: AuthorityError) -> Self {
        match error {
            AuthorityError::StaleEpoch { .. } => {
                NodError::policy("authority.stale_epoch", error.to_string(), false)
            }
            AuthorityError::StaleVersion { .. } => {
                NodError::policy("authority.stale_version", error.to_string(), false)
            }
            AuthorityError::LeaseConflict { .. } => {
                NodError::policy("authority.lease_conflict", error.to_string(), false)
            }
            AuthorityError::LeaseNotFound(_) => {
                NodError::policy("authority.lease_not_found", error.to_string(), false)
            }
            AuthorityError::Unauthorized => {
                NodError::unauthorized("authority signer is not authorized")
            }
            AuthorityError::WrongTenant | AuthorityError::WrongTrustDomain => {
                NodError::refused(error.to_string())
            }
            AuthorityError::InvalidInput(_) => NodError::config(error.to_string()),
        }
    }
}

/// Persisted desired-state authority and lease state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityState {
    /// Configured tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Configured trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Highest accepted authority epoch.
    #[serde(default)]
    pub authority_epoch: u64,
    /// Last accepted desired-state revision.
    #[serde(default)]
    pub desired: Option<DesiredStateRecord>,
    /// Current desired-state lease, if any.
    #[serde(default)]
    pub lease: Option<DesiredStateLease>,
}

impl AuthorityState {
    /// Creates an empty state bound to the node's tenant/trust domain.
    pub fn new(tenant: Option<String>, trust_domain: Option<String>) -> Self {
        Self {
            tenant,
            trust_domain,
            authority_epoch: 0,
            desired: None,
            lease: None,
        }
    }

    /// The active lease at `now`, if it has not expired.
    pub fn active_lease(&self, now: Timestamp) -> Option<&DesiredStateLease> {
        self.lease.as_ref().filter(|lease| lease.is_active(now))
    }

    /// Rejects a stale epoch for an operation request or update.
    pub fn validate_epoch(&self, epoch: u64) -> Result<(), AuthorityError> {
        if self.authority_epoch > 0 && epoch < self.authority_epoch {
            return Err(AuthorityError::StaleEpoch {
                current: self.authority_epoch,
                provided: epoch,
            });
        }
        Ok(())
    }

    fn check_binding(
        &self,
        tenant: Option<&str>,
        trust_domain: Option<&str>,
    ) -> Result<(), AuthorityError> {
        if let Some(expected) = &self.tenant {
            if tenant != Some(expected.as_str()) {
                return Err(AuthorityError::WrongTenant);
            }
        }
        if let Some(expected) = &self.trust_domain {
            if trust_domain != Some(expected.as_str()) {
                return Err(AuthorityError::WrongTrustDomain);
            }
        }
        Ok(())
    }

    /// Applies a verified desired-state update.
    pub fn apply_desired_state(
        &mut self,
        intent: DesiredStateIntent,
        now: Timestamp,
    ) -> Result<DesiredStateRecord, AuthorityError> {
        if intent.version == 0 || intent.authority_epoch == 0 {
            return Err(AuthorityError::InvalidInput(
                "desired-state version and authority_epoch must be greater than zero".into(),
            ));
        }
        if intent.revision.trim().is_empty() || intent.revision.len() > MAX_REVISION_LEN {
            return Err(AuthorityError::InvalidInput(
                "desired-state revision must be 1..=256 characters".into(),
            ));
        }
        if intent.digest.trim().is_empty() || intent.digest.len() > MAX_DIGEST_LEN {
            return Err(AuthorityError::InvalidInput(
                "desired-state digest must be 1..=256 characters".into(),
            ));
        }
        self.check_binding(intent.tenant.as_deref(), intent.trust_domain.as_deref())?;
        self.validate_epoch(intent.authority_epoch)?;
        if let Some(lease) = self.active_lease(now) {
            if lease.authority_epoch > intent.authority_epoch {
                return Err(AuthorityError::StaleEpoch {
                    current: lease.authority_epoch,
                    provided: intent.authority_epoch,
                });
            }
            if lease.authority_epoch == intent.authority_epoch && lease.holder != intent.signer {
                return Err(AuthorityError::LeaseConflict {
                    holder: lease.holder,
                });
            }
        }
        if intent.authority_epoch == self.authority_epoch {
            if let Some(current) = &self.desired {
                if intent.version <= current.version {
                    return Err(AuthorityError::StaleVersion {
                        current: current.version,
                        provided: intent.version,
                    });
                }
            }
        }
        let record = DesiredStateRecord {
            version: intent.version,
            authority_epoch: intent.authority_epoch,
            revision: intent.revision,
            digest: intent.digest,
            signer: intent.signer,
            updated_at: now,
        };
        if intent.authority_epoch > self.authority_epoch {
            self.authority_epoch = intent.authority_epoch;
            if self
                .lease
                .as_ref()
                .is_some_and(|lease| lease.authority_epoch < intent.authority_epoch)
            {
                self.lease = None;
            }
        }
        self.desired = Some(record.clone());
        Ok(record)
    }

    /// Applies a verified lease renewal/acquire.
    pub fn apply_lease_renew(
        &mut self,
        intent: LeaseRenewIntent,
        now: Timestamp,
    ) -> Result<DesiredStateLease, AuthorityError> {
        if intent.lease_id.trim().is_empty() || intent.lease_id.len() > 256 {
            return Err(AuthorityError::InvalidInput(
                "lease_id must be 1..=256 characters".into(),
            ));
        }
        if intent.authority_epoch == 0 {
            return Err(AuthorityError::InvalidInput(
                "lease authority_epoch must be greater than zero".into(),
            ));
        }
        if intent.expires_at <= intent.issued_at {
            return Err(AuthorityError::InvalidInput(
                "lease expires_at must be after issued_at".into(),
            ));
        }
        if intent.expires_at <= now {
            return Err(AuthorityError::InvalidInput(
                "lease is already expired".into(),
            ));
        }
        self.validate_epoch(intent.authority_epoch)?;
        if let Some(current) = self.active_lease(now) {
            if current.authority_epoch > intent.authority_epoch {
                return Err(AuthorityError::StaleEpoch {
                    current: current.authority_epoch,
                    provided: intent.authority_epoch,
                });
            }
            if current.authority_epoch == intent.authority_epoch
                && (current.lease_id != intent.lease_id || current.holder != intent.holder)
            {
                return Err(AuthorityError::LeaseConflict {
                    holder: current.holder,
                });
            }
            if current.authority_epoch == intent.authority_epoch
                && intent.expires_at < current.expires_at
            {
                return Err(AuthorityError::InvalidInput(
                    "lease renewal must not shorten the expiry".into(),
                ));
            }
        }
        let lease = DesiredStateLease {
            lease_id: intent.lease_id,
            authority_epoch: intent.authority_epoch,
            holder: intent.holder,
            issued_at: intent.issued_at,
            expires_at: intent.expires_at,
            signer: intent.signer,
        };
        if intent.authority_epoch > self.authority_epoch {
            self.authority_epoch = intent.authority_epoch;
        }
        self.lease = Some(lease.clone());
        Ok(lease)
    }

    /// Applies a verified lease revocation.
    pub fn apply_lease_revoke(
        &mut self,
        intent: LeaseRevokeIntent,
        _now: Timestamp,
    ) -> Result<(), AuthorityError> {
        if intent.lease_id.trim().is_empty() || intent.lease_id.len() > 256 {
            return Err(AuthorityError::InvalidInput(
                "lease_id must be 1..=256 characters".into(),
            ));
        }
        if intent.reason.trim().is_empty() || intent.reason.len() > 512 {
            return Err(AuthorityError::InvalidInput(
                "lease revocation reason must be 1..=512 characters".into(),
            ));
        }
        self.validate_epoch(intent.authority_epoch)?;
        let Some(lease) = &self.lease else {
            return Err(AuthorityError::LeaseNotFound(intent.lease_id));
        };
        if lease.lease_id != intent.lease_id {
            return Err(AuthorityError::LeaseNotFound(intent.lease_id));
        }
        if lease.authority_epoch > intent.authority_epoch {
            return Err(AuthorityError::StaleEpoch {
                current: lease.authority_epoch,
                provided: intent.authority_epoch,
            });
        }
        self.lease = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn node(seed: u8) -> NodeId {
        crate::identity::NodeKeypair::from_secret_bytes([seed; 32]).node_id()
    }

    fn now() -> Timestamp {
        from_unix_secs(1_700_000_000)
    }

    fn intent(version: u64, epoch: u64, signer: NodeId) -> DesiredStateIntent {
        DesiredStateIntent {
            version,
            authority_epoch: epoch,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            revision: format!("rev-{version}"),
            digest: "a".repeat(64),
            signer,
        }
    }

    #[test]
    fn desired_state_is_monotonic_and_rejects_stale_epoch_and_version() {
        let mut state = AuthorityState::new(Some("acme".into()), Some("default".into()));
        let signer = node(1);
        let record = state
            .apply_desired_state(intent(1, 1, signer), now())
            .unwrap();
        assert_eq!(record.version, 1);
        assert_eq!(state.authority_epoch, 1);

        let stale = state
            .apply_desired_state(intent(1, 1, signer), now())
            .unwrap_err();
        assert!(matches!(stale, AuthorityError::StaleVersion { .. }));
        state
            .apply_desired_state(intent(2, 2, signer), now())
            .unwrap();
        assert_eq!(state.authority_epoch, 2);
        let stale_epoch = state
            .apply_desired_state(intent(3, 1, signer), now())
            .unwrap_err();
        assert!(matches!(stale_epoch, AuthorityError::StaleEpoch { .. }));
    }

    #[test]
    fn lease_blocks_other_holders_and_expires_for_takeover() {
        let mut state = AuthorityState::new(Some("acme".into()), Some("default".into()));
        let authority = node(9);
        let first = node(1);
        let second = node(2);
        let lease = state
            .apply_lease_renew(
                LeaseRenewIntent {
                    lease_id: "lease-1".into(),
                    authority_epoch: 1,
                    holder: first,
                    issued_at: now(),
                    expires_at: from_unix_secs(1_700_000_060),
                    signer: authority,
                },
                now(),
            )
            .unwrap();
        assert_eq!(lease.holder, first);

        let conflict = state
            .apply_lease_renew(
                LeaseRenewIntent {
                    lease_id: "lease-2".into(),
                    authority_epoch: 1,
                    holder: second,
                    issued_at: now(),
                    expires_at: from_unix_secs(1_700_000_120),
                    signer: authority,
                },
                now(),
            )
            .unwrap_err();
        assert!(matches!(conflict, AuthorityError::LeaseConflict { .. }));

        let update = state
            .apply_desired_state(intent(1, 1, second), now())
            .unwrap_err();
        assert!(matches!(update, AuthorityError::LeaseConflict { .. }));

        // After expiry the second holder can acquire a lease.
        let later = from_unix_secs(1_700_000_061);
        state
            .apply_lease_renew(
                LeaseRenewIntent {
                    lease_id: "lease-2".into(),
                    authority_epoch: 1,
                    holder: second,
                    issued_at: later,
                    expires_at: from_unix_secs(1_700_000_180),
                    signer: authority,
                },
                later,
            )
            .unwrap();
        assert_eq!(state.active_lease(later).unwrap().holder, second);

        // Revocation is epoch-checked and removes the lease.
        let stale_revoke = state
            .apply_lease_revoke(
                LeaseRevokeIntent {
                    lease_id: "lease-2".into(),
                    authority_epoch: 0,
                    reason: "operator".into(),
                    signer: authority,
                },
                later,
            )
            .unwrap_err();
        assert!(matches!(stale_revoke, AuthorityError::StaleEpoch { .. }));
        state
            .apply_lease_revoke(
                LeaseRevokeIntent {
                    lease_id: "lease-2".into(),
                    authority_epoch: 1,
                    reason: "operator".into(),
                    signer: authority,
                },
                later,
            )
            .unwrap();
        assert!(state.active_lease(later).is_none());
    }

    #[test]
    fn wrong_tenant_and_trust_domain_are_rejected() {
        let mut state = AuthorityState::new(Some("acme".into()), Some("default".into()));
        let mut update = intent(1, 1, node(1));
        update.tenant = Some("other".into());
        assert_eq!(
            state.apply_desired_state(update, now()).unwrap_err(),
            AuthorityError::WrongTenant
        );
        let mut update = intent(1, 1, node(1));
        update.trust_domain = Some("other".into());
        assert_eq!(
            state.apply_desired_state(update, now()).unwrap_err(),
            AuthorityError::WrongTrustDomain
        );
    }
    #[test]
    fn higher_authority_epoch_supersedes_an_active_lease() {
        let mut state = AuthorityState::new(Some("acme".into()), Some("default".into()));
        let authority = node(9);
        let first = node(1);
        let second = node(2);
        state
            .apply_lease_renew(
                LeaseRenewIntent {
                    lease_id: "lease-1".into(),
                    authority_epoch: 1,
                    holder: first,
                    issued_at: now(),
                    expires_at: from_unix_secs(1_700_000_060),
                    signer: authority,
                },
                now(),
            )
            .unwrap();
        let mut update = intent(1, 2, second);
        update.revision = "epoch-2".into();
        state.apply_desired_state(update, now()).unwrap();
        assert_eq!(state.authority_epoch, 2);
        assert!(state.active_lease(now()).is_none());
        let lease = state
            .apply_lease_renew(
                LeaseRenewIntent {
                    lease_id: "lease-2".into(),
                    authority_epoch: 2,
                    holder: second,
                    issued_at: now(),
                    expires_at: from_unix_secs(1_700_000_120),
                    signer: authority,
                },
                now(),
            )
            .unwrap();
        assert_eq!(lease.holder, second);
        assert_eq!(lease.authority_epoch, 2);
    }
}
