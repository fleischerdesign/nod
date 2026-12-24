//! Read-only availability hints sourced from an I7 coordinator snapshot store.
//!
//! Nodes never mutate the coordinator's snapshot; this adapter exposes only
//! active, unexpired, namespace-scoped hints from an existing coordinator
//! snapshot (for example a shared state snapshot provisioned in-process or by
//! a test harness). Hints are advisory: the application still requires explicit
//! configured peer grants and validates them at request time.

use std::sync::Arc;

use async_trait::async_trait;

use nod_domain::cache::model::CacheNamespace;
use nod_domain::cache::peer::CacheAvailabilityRecord;
use nod_domain::errors::NodError;
use nod_domain::ports::cache_peer::CacheAvailabilityHintPort;
use nod_domain::ports::coordinator::CoordinatorSnapshotStorePort;
use nod_domain::time::Timestamp;

/// Snapshot-store-backed availability hint reader.
pub struct SnapshotCacheAvailabilityHints {
    store: Arc<dyn CoordinatorSnapshotStorePort>,
}

impl std::fmt::Debug for SnapshotCacheAvailabilityHints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotCacheAvailabilityHints")
            .finish_non_exhaustive()
    }
}

impl SnapshotCacheAvailabilityHints {
    /// Builds a hint reader over an existing snapshot store.
    pub fn new(store: Arc<dyn CoordinatorSnapshotStorePort>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl CacheAvailabilityHintPort for SnapshotCacheAvailabilityHints {
    async fn hints(
        &self,
        namespace: &CacheNamespace,
        now: Timestamp,
    ) -> Result<Vec<CacheAvailabilityRecord>, NodError> {
        namespace.validate()?;
        let Some(snapshot) = self.store.load()? else {
            return Ok(Vec::new());
        };
        let mut records: Vec<CacheAvailabilityRecord> = snapshot
            .cache_availability
            .into_iter()
            .filter(|record| {
                record.namespace == *namespace
                    && now < record.expires_at
                    && record.validate().is_ok()
            })
            .collect();
        records.sort_by(|left, right| {
            left.store_path
                .cmp(&right.store_path)
                .then_with(|| left.tier.cmp(&right.tier))
                .then_with(|| left.node_id.cmp(&right.node_id))
                .then_with(|| left.manifest_hash.cmp(&right.manifest_hash))
                .then_with(|| left.expires_at.cmp(&right.expires_at))
        });
        Ok(records)
    }

    async fn publish(&self, _record: &CacheAvailabilityRecord) -> Result<(), NodError> {
        // The coordinator snapshot is owned by the coordinator worker; nodes
        // publish through the coordinator port/messages and never rewrite it.
        Ok(())
    }
}
