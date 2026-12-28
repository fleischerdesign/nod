//! Bounded-retention operation journal and duplicate-request semantics.
//!
//! The journal is a pure state machine; infrastructure persists snapshots in
//! the node's private state. Duplicate requests with the same idempotency key
//! return the recorded in-progress state, result or error instead of running
//! the operation again.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::identity::NodeId;
use crate::time::Timestamp;

/// Default maximum number of retained operation records.
pub const DEFAULT_JOURNAL_CAPACITY: usize = 4096;
/// Default retention window in seconds (24 hours).
pub const DEFAULT_JOURNAL_RETENTION_SECS: i64 = 24 * 60 * 60;

/// Lifecycle state recorded for an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    /// Accepted and still running.
    InProgress,
    /// Completed with a result.
    Completed,
    /// Failed with an error.
    Failed,
    /// Cancelled at a safe point.
    Cancelled,
}

/// One recorded operation request/result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationRecord {
    /// Operation id.
    pub operation_id: String,
    /// Caller idempotency key.
    pub idempotency_key: String,
    /// Originating peer node id, when remote.
    #[serde(default)]
    pub peer: Option<NodeId>,
    /// Required capability.
    pub capability: String,
    /// Current state.
    pub state: JournalState,
    /// Recorded result JSON, when completed/cancelled.
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    /// Recorded error JSON, when failed.
    #[serde(default)]
    pub error: Option<serde_json::Value>,
    /// Last update time.
    pub recorded_at: Timestamp,
    /// Expiry of the retained record.
    pub expires_at: Timestamp,
}

/// Outcome of beginning a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalOutcome {
    /// A fresh operation was accepted and recorded as in progress.
    Accepted(OperationRecord),
    /// Duplicate request for an operation that already finished.
    Duplicate(OperationRecord),
    /// Duplicate request for an operation still in progress.
    InProgress(OperationRecord),
}

/// Journal errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum JournalError {
    /// The journal is at capacity with unexpired records.
    #[error("operation journal capacity exceeded")]
    CapacityExceeded,
    /// The operation id was not found.
    #[error("operation `{0}` was not found")]
    NotFound(String),
    /// A key was reused for a different operation.
    #[error("idempotency key `{0}` was already used for another operation")]
    IdempotencyConflict(String),
    /// Invalid input.
    #[error("invalid operation journal input: {0}")]
    InvalidInput(String),
}

/// Persistent bounded operation journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationJournal {
    /// Maximum retained records.
    pub capacity: usize,
    /// Retention window in seconds.
    pub retention_secs: i64,
    /// Records keyed by `(peer, idempotency_key)`.
    #[serde(default)]
    pub entries: BTreeMap<String, OperationRecord>,
}

impl Default for OperationJournal {
    fn default() -> Self {
        Self::new(DEFAULT_JOURNAL_CAPACITY, DEFAULT_JOURNAL_RETENTION_SECS)
    }
}

impl OperationJournal {
    /// Creates a journal with explicit capacity and retention.
    pub fn new(capacity: usize, retention_secs: i64) -> Self {
        Self {
            capacity: capacity.max(1),
            retention_secs: retention_secs.max(1),
            entries: BTreeMap::new(),
        }
    }

    fn key(peer: Option<NodeId>, idempotency_key: &str) -> String {
        let peer = peer.map(|id| id.to_hex()).unwrap_or_else(|| "local".into());
        format!("{peer}|{idempotency_key}")
    }

    fn validate_key(value: &str, field: &str) -> Result<(), JournalError> {
        if value.trim().is_empty() || value.len() > 256 || value.contains('|') {
            return Err(JournalError::InvalidInput(format!(
                "{field} must be 1..=256 characters without `|`"
            )));
        }
        Ok(())
    }

    /// Removes expired records.
    pub fn prune(&mut self, now: Timestamp) {
        self.entries.retain(|_, record| record.expires_at > now);
    }

    /// Drops records still marked in progress by a previous process.
    ///
    /// Only call when the caller has excluded concurrent execution of the
    /// previous process (for example after acquiring the single daemon runtime
    /// lock on restart): an orphaned `InProgress` record must not block an
    /// idempotent replay forever. Returns the number of removed records.
    pub fn clear_in_progress(&mut self) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, record| record.state != JournalState::InProgress);
        before.saturating_sub(self.entries.len())
    }

    /// Number of retained records.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the journal is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up a record by operation id.
    pub fn by_operation_id(&self, operation_id: &str) -> Option<&OperationRecord> {
        self.entries
            .values()
            .find(|record| record.operation_id == operation_id)
    }

    /// Looks up a record by peer/idempotency key.
    pub fn by_key(&self, peer: Option<NodeId>, idempotency_key: &str) -> Option<&OperationRecord> {
        self.entries.get(&Self::key(peer, idempotency_key))
    }

    /// Begins or deduplicates an operation request.
    pub fn begin(
        &mut self,
        operation_id: &str,
        idempotency_key: &str,
        peer: Option<NodeId>,
        capability: &str,
        now: Timestamp,
    ) -> Result<JournalOutcome, JournalError> {
        Self::validate_key(operation_id, "operation_id")?;
        Self::validate_key(idempotency_key, "idempotency_key")?;
        if capability.trim().is_empty() {
            return Err(JournalError::InvalidInput(
                "capability must not be empty".into(),
            ));
        }
        self.prune(now);
        let key = Self::key(peer, idempotency_key);
        if let Some(existing) = self.entries.get(&key) {
            if existing.operation_id != operation_id {
                return Err(JournalError::IdempotencyConflict(
                    idempotency_key.to_string(),
                ));
            }
            return Ok(match existing.state {
                JournalState::InProgress => JournalOutcome::InProgress(existing.clone()),
                JournalState::Completed | JournalState::Failed | JournalState::Cancelled => {
                    JournalOutcome::Duplicate(existing.clone())
                }
            });
        }
        if let Some(existing) = self.by_operation_id(operation_id) {
            if existing.idempotency_key != idempotency_key || existing.peer != peer {
                return Err(JournalError::IdempotencyConflict(
                    idempotency_key.to_string(),
                ));
            }
        }
        if self.entries.len() >= self.capacity {
            return Err(JournalError::CapacityExceeded);
        }
        let record = OperationRecord {
            operation_id: operation_id.to_string(),
            idempotency_key: idempotency_key.to_string(),
            peer,
            capability: capability.to_string(),
            state: JournalState::InProgress,
            result: None,
            error: None,
            recorded_at: now,
            expires_at: now + chrono::Duration::seconds(self.retention_secs),
        };
        self.entries.insert(key, record.clone());
        Ok(JournalOutcome::Accepted(record))
    }

    fn update(
        &mut self,
        operation_id: &str,
        state: JournalState,
        result: Option<serde_json::Value>,
        error: Option<serde_json::Value>,
        now: Timestamp,
    ) -> Result<OperationRecord, JournalError> {
        let key = self
            .entries
            .iter()
            .find(|(_, record)| record.operation_id == operation_id)
            .map(|(key, _)| key.clone())
            .ok_or_else(|| JournalError::NotFound(operation_id.to_string()))?;
        let record = self
            .entries
            .get_mut(&key)
            .expect("key was found in the same map");
        record.state = state;
        record.result = result;
        record.error = error;
        record.recorded_at = now;
        record.expires_at = now + chrono::Duration::seconds(self.retention_secs);
        Ok(record.clone())
    }

    /// Records a completed result.
    pub fn complete(
        &mut self,
        operation_id: &str,
        result: serde_json::Value,
        now: Timestamp,
    ) -> Result<OperationRecord, JournalError> {
        self.update(
            operation_id,
            JournalState::Completed,
            Some(result),
            None,
            now,
        )
    }

    /// Records a failure.
    pub fn fail(
        &mut self,
        operation_id: &str,
        error: serde_json::Value,
        now: Timestamp,
    ) -> Result<OperationRecord, JournalError> {
        self.update(operation_id, JournalState::Failed, None, Some(error), now)
    }

    /// Records a safe-point cancellation with its final state.
    pub fn cancel(
        &mut self,
        operation_id: &str,
        final_state: serde_json::Value,
        now: Timestamp,
    ) -> Result<OperationRecord, JournalError> {
        self.update(
            operation_id,
            JournalState::Cancelled,
            Some(final_state),
            None,
            now,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn now() -> Timestamp {
        from_unix_secs(1_700_000_000)
    }

    #[test]
    fn duplicate_requests_return_recorded_state_and_result() {
        let mut journal = OperationJournal::new(8, 3600);
        let first = journal
            .begin("op-1", "key-1", None, "exec.status", now())
            .unwrap();
        assert!(matches!(first, JournalOutcome::Accepted(_)));
        let duplicate = journal
            .begin("op-1", "key-1", None, "exec.status", now())
            .unwrap();
        assert!(matches!(duplicate, JournalOutcome::InProgress(_)));

        journal
            .complete("op-1", serde_json::json!({"ok": true}), now())
            .unwrap();
        let duplicate = journal
            .begin("op-1", "key-1", None, "exec.status", now())
            .unwrap();
        match duplicate {
            JournalOutcome::Duplicate(record) => {
                assert_eq!(record.state, JournalState::Completed);
                assert_eq!(record.result, Some(serde_json::json!({"ok": true})));
            }
            other => panic!("expected duplicate result, got {other:?}"),
        }
    }

    #[test]
    fn idempotency_conflict_and_retention_capacity() {
        let mut journal = OperationJournal::new(2, 10);
        journal
            .begin("op-1", "key-1", None, "exec.status", now())
            .unwrap();
        assert_eq!(
            journal.begin("op-2", "key-1", None, "exec.status", now()),
            Err(JournalError::IdempotencyConflict("key-1".into()))
        );
        journal
            .begin("op-2", "key-2", None, "exec.status", now())
            .unwrap();
        assert_eq!(
            journal.begin("op-3", "key-3", None, "exec.status", now()),
            Err(JournalError::CapacityExceeded)
        );
        // Expired records are pruned before capacity is checked.
        let later = from_unix_secs(1_700_000_011);
        journal
            .begin("op-3", "key-3", None, "exec.status", later)
            .unwrap();
        assert_eq!(journal.len(), 1);
    }

    #[test]
    fn clear_in_progress_removes_only_orphaned_running_records() {
        let mut journal = OperationJournal::new(8, 3600);
        journal
            .begin("op-run", "key-run", None, "exec.activate", now())
            .unwrap();
        journal
            .begin("op-done", "key-done", None, "exec.status", now())
            .unwrap();
        journal
            .complete("op-done", serde_json::json!({"ok": true}), now())
            .unwrap();
        assert_eq!(journal.clear_in_progress(), 1);
        assert!(journal.by_operation_id("op-run").is_none());
        assert!(journal.by_operation_id("op-done").is_some());
        // The cleared idempotency key is immediately usable again.
        let replay = journal
            .begin("op-run", "key-run", None, "exec.activate", now())
            .unwrap();
        assert!(matches!(replay, JournalOutcome::Accepted(_)));
    }

    #[test]
    fn failure_and_cancellation_are_recorded() {
        let mut journal = OperationJournal::new(8, 3600);
        journal
            .begin("op-fail", "key-fail", None, "exec.status", now())
            .unwrap();
        let failed = journal
            .fail("op-fail", serde_json::json!({"code": "internal"}), now())
            .unwrap();
        assert_eq!(failed.state, JournalState::Failed);
        assert_eq!(failed.error, Some(serde_json::json!({"code": "internal"})));

        journal
            .begin("op-cancel", "key-cancel", None, "exec.status", now())
            .unwrap();
        let cancelled = journal
            .cancel(
                "op-cancel",
                serde_json::json!({"final_state": "idle"}),
                now(),
            )
            .unwrap();
        assert_eq!(cancelled.state, JournalState::Cancelled);
        assert_eq!(
            cancelled.result,
            Some(serde_json::json!({"final_state": "idle"}))
        );
        assert_eq!(
            journal.complete("missing", serde_json::json!({}), now()),
            Err(JournalError::NotFound("missing".into()))
        );
    }
}
