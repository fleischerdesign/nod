//! Daemon audit application service (H4).
//!
//! Owns daemon-assigned timestamps/actors, control-plane rate limiting and
//! delegates chain/signature persistence to an [`AuditAdminPort`].

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::domain::actor::Actor;
use crate::domain::audit::AuditEntry;
use crate::domain::errors::NodError;
use crate::domain::ports::audit_store::{AuditAdminPort, AuditInfo, AuditVerifyResult};
use crate::domain::time::now;

/// Maximum audit records accepted through the control rate limiter per second.
pub const MAX_AUDIT_RECORDS_PER_SECOND: usize = 100;

/// Application service for the daemon-private audit log.
#[derive(Clone)]
pub struct AuditService {
    store: Arc<dyn AuditAdminPort>,
    rate_window: Arc<Mutex<VecDeque<Instant>>>,
}

impl std::fmt::Debug for AuditService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditService").finish_non_exhaustive()
    }
}

impl AuditService {
    /// Builds the service over a signed audit store.
    pub fn new(store: Arc<dyn AuditAdminPort>) -> Self {
        Self {
            store,
            rate_window: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn check_rate_limit(&self) -> Result<(), NodError> {
        let now = Instant::now();
        let mut window = self
            .rate_window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while window
            .front()
            .is_some_and(|instant| now.duration_since(*instant) > Duration::from_secs(1))
        {
            window.pop_front();
        }
        if window.len() >= MAX_AUDIT_RECORDS_PER_SECOND {
            return Err(NodError::rate_limited(
                "audit record rate limit exceeded",
                Some(1),
            ));
        }
        window.push_back(now);
        Ok(())
    }

    /// Records one entry with the daemon-assigned timestamp and actor.
    pub async fn record(
        &self,
        actor: &Actor,
        mut entry: AuditEntry,
    ) -> Result<AuditEntry, NodError> {
        self.check_rate_limit()?;
        entry.at = now();
        entry.actor = Some(actor.clone());
        entry.version = None;
        entry.seq = None;
        entry.prev_hash = None;
        entry.hash = None;
        entry.signature = None;
        entry.key_id = None;
        self.store.record_signed(entry).await
    }

    /// Lists entries newest-first.
    pub async fn list(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        self.store.list(host, limit).await
    }

    /// Verifies the chain and signatures.
    pub async fn verify(&self) -> Result<AuditVerifyResult, NodError> {
        self.store.verify().await
    }

    /// Public key information.
    pub async fn info(&self) -> Result<AuditInfo, NodError> {
        self.store.info().await
    }
}
