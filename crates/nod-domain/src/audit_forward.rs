//! Node-signed audit records and bounded offline forwarding buffer.
//!
//! The existing daemon audit log is an Ed25519 hash chain signed with the
//! node's audit key. Forwarding wraps each signed entry with a node-key
//! signature so a peer can authenticate the record over the node protocol;
//! the outbox buffers records while a peer is offline and advances only on
//! explicit acknowledgements.

use std::collections::{BTreeMap, VecDeque};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::audit::AuditEntry;
use crate::canonical::canonical_json;
use crate::errors::NodError;
use crate::identity::{NodeId, NodeKeypair, Signature};

/// Errors from audit forwarding and offline buffering.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuditForwardError {
    /// Node signature did not verify.
    #[error("invalid audit record signature")]
    InvalidSignature,
    /// Sequence or entry metadata mismatch.
    #[error("invalid audit sequence: {0}")]
    InvalidSequence(String),
    /// Offline buffer is full (backpressure).
    #[error("audit outbox is full")]
    OutboxFull,
    /// Batch id was not issued by this outbox.
    #[error("unknown audit batch `{0}`")]
    UnknownBatch(String),
    /// Acknowledgement did not match the pending batch.
    #[error("invalid audit acknowledgement: {0}")]
    InvalidAck(String),
    /// Invalid input.
    #[error("invalid audit forwarding input: {0}")]
    InvalidInput(String),
}

impl From<AuditForwardError> for NodError {
    fn from(error: AuditForwardError) -> Self {
        match error {
            AuditForwardError::OutboxFull => {
                NodError::rate_limited("audit forwarding buffer is full", Some(1))
            }
            AuditForwardError::InvalidSignature => {
                NodError::policy("audit.forward_invalid", error.to_string(), false)
            }
            AuditForwardError::InvalidSequence(_)
            | AuditForwardError::UnknownBatch(_)
            | AuditForwardError::InvalidAck(_) => {
                NodError::policy("audit.forward_invalid", error.to_string(), false)
            }
            AuditForwardError::InvalidInput(_) => NodError::config(error.to_string()),
        }
    }
}

/// One signed audit record forwarded from a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SignedAuditRecord {
    /// Originating node id.
    pub node_id: NodeId,
    /// Monotonic audit sequence.
    pub sequence: u64,
    /// Signed audit entry payload.
    pub entry: AuditEntry,
    /// Node signature over the canonical entry bytes.
    pub signature: Signature,
}

impl SignedAuditRecord {
    /// Builds a node-signed record from a signed audit entry.
    pub fn from_entry(keypair: &NodeKeypair, entry: AuditEntry) -> Result<Self, AuditForwardError> {
        let sequence = entry.seq.ok_or_else(|| {
            AuditForwardError::InvalidSequence("entry is missing its signed sequence".into())
        })?;
        if sequence == 0 || !entry.is_signed() {
            return Err(AuditForwardError::InvalidSequence(
                "entry must be signed with a positive sequence".into(),
            ));
        }
        let bytes = canonical_json(&entry)
            .map_err(|error| AuditForwardError::InvalidInput(error.to_string()))?;
        let signature = keypair.sign(&bytes);
        Ok(Self {
            node_id: keypair.node_id(),
            sequence,
            entry,
            signature,
        })
    }

    /// Validates the record's structural invariants.
    pub fn validate(&self) -> Result<(), AuditForwardError> {
        if self.sequence == 0 {
            return Err(AuditForwardError::InvalidSequence(
                "sequence must be greater than zero".into(),
            ));
        }
        if self.entry.seq != Some(self.sequence) {
            return Err(AuditForwardError::InvalidSequence(
                "entry sequence does not match record sequence".into(),
            ));
        }
        if !self.entry.is_signed() {
            return Err(AuditForwardError::InvalidSequence(
                "entry is missing signed audit fields".into(),
            ));
        }
        Ok(())
    }

    /// Verifies the node signature over the canonical entry bytes.
    pub fn verify(&self) -> Result<(), AuditForwardError> {
        self.validate()?;
        let bytes = canonical_json(&self.entry)
            .map_err(|error| AuditForwardError::InvalidInput(error.to_string()))?;
        if !self.node_id.verify(&bytes, &self.signature) {
            return Err(AuditForwardError::InvalidSignature);
        }
        Ok(())
    }
}

/// One forwarding batch ready for transmission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditForwardBatch {
    /// Batch identifier used by the acknowledgement.
    pub batch_id: String,
    /// Originating node id.
    pub node_id: NodeId,
    /// First sequence in the batch.
    pub from_sequence: u64,
    /// Last sequence in the batch.
    pub to_sequence: u64,
    /// Records in sequence order.
    pub records: Vec<SignedAuditRecord>,
}

/// Bounded offline audit outbox with acknowledgement-driven retention.
#[derive(Debug, Clone)]
pub struct AuditOutbox {
    capacity: usize,
    records: VecDeque<SignedAuditRecord>,
    pending: BTreeMap<String, (u64, u64)>,
    next_batch: u64,
}

impl AuditOutbox {
    /// Creates an outbox retaining at most `capacity` records.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            records: VecDeque::new(),
            pending: BTreeMap::new(),
            next_batch: 1,
        }
    }

    /// Enqueues one verified node-signed record.
    pub fn enqueue(&mut self, record: SignedAuditRecord) -> Result<(), AuditForwardError> {
        record.verify()?;
        if let Some(last) = self.records.back() {
            if record.sequence <= last.sequence {
                return Err(AuditForwardError::InvalidSequence(
                    "outbox sequence must increase".into(),
                ));
            }
        }
        if self.records.len() >= self.capacity {
            return Err(AuditForwardError::OutboxFull);
        }
        self.records.push_back(record);
        Ok(())
    }

    /// Builds the next contiguous batch of at most `max_records` records.
    pub fn next_batch(&mut self, max_records: usize) -> Option<AuditForwardBatch> {
        let max_records = max_records.max(1);
        let first = self.records.front()?;
        let node_id = first.node_id;
        let from_sequence = first.sequence;
        let mut records = Vec::new();
        let mut expected = from_sequence;
        for record in self.records.iter().take(max_records) {
            if record.node_id != node_id || record.sequence != expected {
                break;
            }
            records.push(record.clone());
            expected = expected.saturating_add(1);
        }
        let to_sequence = records.last()?.sequence;
        let batch_id = format!(
            "{node_id}:{from_sequence}:{to_sequence}:{}",
            self.next_batch
        );
        self.next_batch = self.next_batch.saturating_add(1);
        self.pending
            .insert(batch_id.clone(), (from_sequence, to_sequence));
        Some(AuditForwardBatch {
            batch_id,
            node_id,
            from_sequence,
            to_sequence,
            records,
        })
    }

    /// Applies an acknowledgement, removing records through `through_sequence`.
    pub fn acknowledge(
        &mut self,
        batch_id: &str,
        through_sequence: u64,
    ) -> Result<usize, AuditForwardError> {
        let Some(&(from, to)) = self.pending.get(batch_id) else {
            return Err(AuditForwardError::UnknownBatch(batch_id.to_string()));
        };
        if through_sequence < from || through_sequence > to {
            return Err(AuditForwardError::InvalidAck(format!(
                "ack sequence {through_sequence} is outside batch {from}..={to}"
            )));
        }
        let mut removed = 0;
        while let Some(front) = self.records.front() {
            if front.sequence > through_sequence {
                break;
            }
            self.records.pop_front();
            removed += 1;
        }
        if through_sequence >= to {
            self.pending.remove(batch_id);
        } else {
            self.pending
                .insert(batch_id.to_string(), (through_sequence + 1, to));
        }
        Ok(removed)
    }

    /// Number of buffered records.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether the outbox is empty.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Buffered records in sequence order.
    pub fn records(&self) -> impl Iterator<Item = &SignedAuditRecord> {
        self.records.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditOperation;
    use crate::identity::NodeKeypair;
    use crate::time::from_unix_secs;

    fn signed_entry(seq: u64, node: &NodeKeypair) -> AuditEntry {
        let mut entry = AuditEntry::at(
            from_unix_secs(1_700_000_000 + seq),
            "atlas",
            AuditOperation::deploy(),
            "completed",
        )
        .with_actor_chain(vec![crate::trust::Principal::platform(
            "acme",
            "alice",
            vec!["operator".into()],
        )]);
        entry.version = Some(crate::audit::AUDIT_ENTRY_VERSION);
        entry.seq = Some(seq);
        entry.prev_hash = Some(crate::audit::AUDIT_GENESIS_PREV_HASH.to_string());
        entry.hash = Some("a".repeat(64));
        entry.signature = Some("b".repeat(128));
        entry.key_id = Some("c".repeat(64));
        let bytes = canonical_json(&entry).unwrap();
        let node_sig = node.sign(&bytes);
        // The entry's audit-key signature is opaque here; the node signature
        // is what forwarding authenticates.
        entry.signature = Some(node_sig.to_hex());
        entry
    }

    fn record(seq: u64, node: &NodeKeypair) -> SignedAuditRecord {
        let entry = signed_entry(seq, node);
        let mut record = SignedAuditRecord {
            node_id: node.node_id(),
            sequence: seq,
            entry: entry.clone(),
            signature: crate::identity::Signature::from_bytes([0; 64]),
        };
        let bytes = canonical_json(&entry).unwrap();
        record.signature = node.sign(&bytes);
        record
    }

    #[test]
    fn offline_outbox_buffers_batches_acks_and_backpressures() {
        let node = NodeKeypair::from_secret_bytes([5; 32]);
        let mut outbox = AuditOutbox::new(2);
        outbox.enqueue(record(1, &node)).unwrap();
        outbox.enqueue(record(2, &node)).unwrap();
        assert!(matches!(
            outbox.enqueue(record(3, &node)).unwrap_err(),
            AuditForwardError::OutboxFull
        ));
        let batch = outbox.next_batch(10).unwrap();
        assert_eq!(batch.records.len(), 2);
        assert_eq!(batch.from_sequence, 1);
        assert_eq!(batch.to_sequence, 2);
        assert_eq!(outbox.acknowledge(&batch.batch_id, 2).unwrap(), 2);
        assert!(outbox.is_empty());
        assert!(matches!(
            outbox.acknowledge(&batch.batch_id, 2).unwrap_err(),
            AuditForwardError::UnknownBatch(_)
        ));
        outbox.enqueue(record(3, &node)).unwrap();
        assert_eq!(outbox.len(), 1);
    }

    #[test]
    fn tampered_forwarded_record_is_rejected() {
        let node = NodeKeypair::from_secret_bytes([6; 32]);
        let mut rec = record(1, &node);
        rec.entry.host = "tampered".into();
        assert_eq!(
            rec.verify().unwrap_err(),
            AuditForwardError::InvalidSignature
        );
        let rec = record(2, &node);
        rec.verify().unwrap();
    }
}
