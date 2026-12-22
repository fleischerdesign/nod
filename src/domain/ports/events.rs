//! Event observation ports: emission sink, journal and live broadcast.

use async_trait::async_trait;

use crate::domain::errors::NodError;
use crate::domain::event::{Event, EventCursor, EventRecord, EventsPage};

/// Synchronous sink use cases emit events into.
///
/// The CLI binds a stream writer, the daemon binds its event bus, and tests
/// bind a recorder. Use cases only call `emit`; sequencing, timestamps and
/// persistence are the sink's concern.
pub trait EventSink: Send + Sync {
    /// Emits one event.
    fn emit(&self, event: Event);
}

/// Persistent event journal read/write port.
///
/// Synchronous by design: the event bus is the single writer and appends a
/// record before publishing it, so a follower that subscribes first can never
/// miss an event that was emitted before it started replaying the journal.
pub trait EventLogPort: Send + Sync {
    /// Appends one already-sequenced record.
    fn append(&self, record: EventRecord) -> Result<(), NodError>;

    /// Reads a page of records after `after`, or the last `tail` records when
    /// no cursor is given, capped by `limit`.
    fn read(
        &self,
        after: Option<&EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, NodError>;

    /// Flushes any buffered writes; adapters that write synchronously may keep
    /// the default no-op.
    fn flush(&self) -> Result<(), NodError> {
        Ok(())
    }
}

/// A live subscription fell behind its broadcast buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventSubscriptionError {
    /// The receiver lagged behind the broadcast ring.
    Lagged,
}

/// One live subscription to the event broadcast.
#[async_trait]
pub trait EventSubscriptionPort: Send {
    /// Receives the next live record, `Err(Lagged)` when the receiver fell
    /// behind, or `None` when the broadcaster closed.
    async fn recv(&mut self) -> Option<Result<EventRecord, EventSubscriptionError>>;

    /// Receives a record without waiting, or `None` when none is buffered or
    /// the broadcaster has closed.
    ///
    /// Adapters that cannot poll should keep the default, which reports no
    /// buffered records.
    fn try_recv(&mut self) -> Option<Result<EventRecord, EventSubscriptionError>> {
        None
    }
}

/// In-memory live event broadcaster.
pub trait EventBroadcastPort: Send + Sync {
    /// Publishes a sequenced record to all current subscribers.
    fn publish(&self, record: EventRecord);

    /// Subscribes to future records before any replay begins.
    fn subscribe(&self) -> Box<dyn EventSubscriptionPort>;
}
