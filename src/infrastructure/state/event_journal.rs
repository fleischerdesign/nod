//! Durable event journal and live broadcast adapters (ADR-048).
//!
//! The journal is `events.jsonl` in the state directory. Each line is one
//! `EventRecord`; appends are serialized by a single mutex, flushed and
//! `sync_data`-ed, and rotate the current file to `events.jsonl.1` when a new
//! record would exceed the configured size, shifting `.1` -> `.2` -> `.3` and
//! dropping anything older than `.3`.
//!
//! Corrupted or partial lines (for example after a crash mid-append) are
//! skipped with a warning; valid records are still returned. Missing files are
//! treated as empty history.
//!
//! `TokioEventBroadcast` is the in-memory live path: `tokio::sync::broadcast`
//! with a bounded buffer; a receiver that falls behind reports `Lagged` so the
//! follow task can close the subscription with reason `lagged`.

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;

use crate::domain::errors::NodError;
use crate::domain::event::{EventCursor, EventRecord, EventsPage};
use crate::domain::ports::events::{
    EventBroadcastPort, EventLogPort, EventSubscriptionError, EventSubscriptionPort,
};
use crate::infrastructure::state::shared::{
    ensure_shared_dir, migrate_legacy_shared_state, open_shared_append, shared_dir,
};

/// Rotation threshold for the current journal file (8 MiB).
pub const MAX_EVENT_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Number of rotated archives kept (`events.jsonl.1..3`).
pub const EVENT_ARCHIVE_COUNT: usize = 3;

/// Default broadcast buffer capacity for live followers.
pub const DEFAULT_BROADCAST_CAPACITY: usize = 1024;

fn cursor_of(record: &EventRecord) -> EventCursor {
    EventCursor::new(record.instance_id.clone(), record.seq)
}

fn read_page(
    records: &[EventRecord],
    after: Option<&EventCursor>,
    tail: Option<u32>,
    limit: Option<u32>,
) -> Result<EventsPage, NodError> {
    if after.is_some() && tail.is_some() {
        return Err(NodError::config("after and tail are mutually exclusive"));
    }

    let latest_cursor = records.last().map(cursor_of);
    let total = records.len();

    let (selected, truncated) = if let Some(cursor) = after {
        let Some(position) = records.iter().position(|record| {
            record.instance_id == cursor.instance_id && record.seq == cursor.seq
        }) else {
            let earliest = records.first().map(cursor_of);
            let latest = records.last().map(cursor_of);
            return Err(NodError::cursor_expired(
                format!("cursor {cursor} is not present in the journal"),
                earliest.map(|value| value.to_string()),
                latest.map(|value| value.to_string()),
            ));
        };
        let mut selected = records[position + 1..].to_vec();
        let mut truncated = false;
        if let Some(limit) = limit {
            let limit = limit as usize;
            if selected.len() > limit {
                selected.truncate(limit);
                truncated = true;
            }
        }
        (selected, truncated)
    } else {
        let tail_count = tail.map(|value| value as usize).unwrap_or(total);
        let start = total.saturating_sub(tail_count);
        let mut truncated = start > 0;
        let mut selected = records[start..].to_vec();
        if let Some(limit) = limit {
            let limit = limit as usize;
            if selected.len() > limit {
                let drop = selected.len() - limit;
                selected.drain(0..drop);
                truncated = true;
            }
        }
        (selected, truncated)
    };

    let next_cursor = selected.last().map(cursor_of);
    Ok(EventsPage {
        records: selected,
        next_cursor,
        latest_cursor,
        truncated,
    })
}

/// JSONL journal with bounded rotation.
pub struct JsonlEventLog {
    base_dir: PathBuf,
    shared_dir: PathBuf,
    max_bytes: u64,
    lock: Mutex<()>,
}

impl JsonlEventLog {
    /// Builds a journal in `<state_dir>/shared` with the standard 8 MiB
    /// rotation limit.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        let base_dir = state_dir.into();
        Self {
            shared_dir: shared_dir(&base_dir),
            base_dir,
            max_bytes: MAX_EVENT_FILE_BYTES,
            lock: Mutex::new(()),
        }
    }

    /// Builds a journal with an explicit rotation limit (for tests).
    pub fn with_max_bytes(state_dir: impl Into<PathBuf>, max_bytes: u64) -> Self {
        let base_dir = state_dir.into();
        Self {
            shared_dir: shared_dir(&base_dir),
            base_dir,
            max_bytes: max_bytes.max(1),
            lock: Mutex::new(()),
        }
    }

    /// Path of the current journal file.
    pub fn current_path(&self) -> PathBuf {
        self.shared_dir.join("events.jsonl")
    }

    /// Path of archive `index` (1 is newest, 3 is oldest).
    pub fn archive_path(&self, index: usize) -> PathBuf {
        self.shared_dir.join(format!("events.jsonl.{index}"))
    }

    fn rotate(&self) -> Result<(), NodError> {
        let current = self.current_path();
        if !current.exists() {
            return Ok(());
        }
        let oldest = self.archive_path(EVENT_ARCHIVE_COUNT);
        if oldest.exists() {
            fs::remove_file(&oldest).map_err(|error| {
                NodError::config(format!(
                    "cannot remove old event archive {}: {error}",
                    oldest.display()
                ))
            })?;
        }
        for index in (2..=EVENT_ARCHIVE_COUNT).rev() {
            let from = self.archive_path(index - 1);
            let to = self.archive_path(index);
            if from.exists() {
                fs::rename(&from, &to).map_err(|error| {
                    NodError::config(format!(
                        "cannot rotate event archive {} -> {}: {error}",
                        from.display(),
                        to.display()
                    ))
                })?;
            }
        }
        fs::rename(&current, self.archive_path(1)).map_err(|error| {
            NodError::config(format!(
                "cannot rotate event journal {}: {error}",
                current.display()
            ))
        })?;
        Ok(())
    }

    fn read_file_into(&self, path: &Path, out: &mut Vec<EventRecord>) -> Result<(), NodError> {
        if !path.exists() {
            return Ok(());
        }
        let file = fs::File::open(path).map_err(|error| {
            NodError::config(format!(
                "cannot read event journal {}: {error}",
                path.display()
            ))
        })?;
        let reader = BufReader::new(file);
        for (line_number, line) in reader.lines().enumerate() {
            let line = line.map_err(|error| {
                NodError::config(format!(
                    "cannot read event journal {}: {error}",
                    path.display()
                ))
            })?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<EventRecord>(&line) {
                Ok(record) => out.push(record),
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    line = line_number + 1,
                    %error,
                    "skipping corrupt event journal line"
                ),
            }
        }
        Ok(())
    }

    fn all_records(&self) -> Result<Vec<EventRecord>, NodError> {
        let mut records = Vec::new();
        for index in (1..=EVENT_ARCHIVE_COUNT).rev() {
            self.read_file_into(&self.archive_path(index), &mut records)?;
        }
        self.read_file_into(&self.current_path(), &mut records)?;
        Ok(records)
    }
}

impl EventLogPort for JsonlEventLog {
    fn append(&self, record: EventRecord) -> Result<(), NodError> {
        let _guard = self.lock.lock().unwrap();
        migrate_legacy_shared_state(&self.base_dir).map_err(|error| {
            NodError::config(format!(
                "cannot prepare event journal dir {}: {error}",
                self.shared_dir.display()
            ))
        })?;
        ensure_shared_dir(&self.shared_dir).map_err(|error| {
            NodError::config(format!(
                "cannot create event journal dir {}: {error}",
                self.shared_dir.display()
            ))
        })?;

        let mut line = serde_json::to_string(&record)
            .map_err(|error| NodError::config(format!("cannot serialize event: {error}")))?;
        line.push('\n');
        let path = self.current_path();
        let current_size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        if current_size > 0 && current_size + line.len() as u64 > self.max_bytes {
            self.rotate()?;
        }

        let mut file = open_shared_append(&path).map_err(|error| {
            NodError::config(format!(
                "cannot open event journal {}: {error}",
                path.display()
            ))
        })?;
        file.write_all(line.as_bytes()).map_err(|error| {
            NodError::config(format!(
                "cannot append event journal {}: {error}",
                path.display()
            ))
        })?;
        file.flush().map_err(|error| {
            NodError::config(format!(
                "cannot flush event journal {}: {error}",
                path.display()
            ))
        })?;
        let _ = file.sync_data();
        Ok(())
    }

    fn read(
        &self,
        after: Option<&EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, NodError> {
        let _guard = self.lock.lock().unwrap();
        let records = self.all_records()?;
        read_page(&records, after, tail, limit)
    }

    fn flush(&self) -> Result<(), NodError> {
        Ok(())
    }
}

/// Bounded in-memory ring implementing the same `EventLogPort` semantics.
pub struct InMemoryEventLog {
    records: Mutex<VecDeque<EventRecord>>,
    capacity: usize,
}

impl InMemoryEventLog {
    /// Builds a ring holding at most `capacity` newest records.
    pub fn new(capacity: usize) -> Self {
        Self {
            records: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
        }
    }
}

impl EventLogPort for InMemoryEventLog {
    fn append(&self, record: EventRecord) -> Result<(), NodError> {
        let mut records = self.records.lock().unwrap();
        records.push_back(record);
        while records.len() > self.capacity {
            records.pop_front();
        }
        Ok(())
    }

    fn read(
        &self,
        after: Option<&EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, NodError> {
        let records: Vec<EventRecord> = self.records.lock().unwrap().iter().cloned().collect();
        read_page(&records, after, tail, limit)
    }
}

/// Tokio broadcast channel adapter for live followers.
pub struct TokioEventBroadcast {
    sender: tokio::sync::broadcast::Sender<EventRecord>,
}

impl TokioEventBroadcast {
    /// Builds a broadcast channel with `capacity` buffered records.
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = tokio::sync::broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// Number of active subscribers.
    pub fn receiver_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

struct TokioEventSubscription {
    receiver: tokio::sync::broadcast::Receiver<EventRecord>,
}

#[async_trait]
impl EventSubscriptionPort for TokioEventSubscription {
    async fn recv(&mut self) -> Option<Result<EventRecord, EventSubscriptionError>> {
        match self.receiver.recv().await {
            Ok(record) => Some(Ok(record)),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                Some(Err(EventSubscriptionError::Lagged))
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
        }
    }

    fn try_recv(&mut self) -> Option<Result<EventRecord, EventSubscriptionError>> {
        match self.receiver.try_recv() {
            Ok(record) => Some(Ok(record)),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                Some(Err(EventSubscriptionError::Lagged))
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => None,
        }
    }
}

impl EventBroadcastPort for TokioEventBroadcast {
    fn publish(&self, record: EventRecord) {
        let _ = self.sender.send(record);
    }

    fn subscribe(&self) -> Box<dyn EventSubscriptionPort> {
        Box::new(TokioEventSubscription {
            receiver: self.sender.subscribe(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::contract::ApiError;
    use crate::domain::event::Event;
    use crate::domain::time::from_unix_secs;
    use tempfile::tempdir;

    fn record(instance: &str, seq: u64) -> EventRecord {
        EventRecord {
            instance_id: instance.to_string(),
            seq,
            at: from_unix_secs(1_700_000_000 + seq),
            event: Event::DaemonPaused {},
        }
    }

    fn write_records(path: &Path, records: &[EventRecord]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut text = String::new();
        for record in records {
            text.push_str(&serde_json::to_string(record).unwrap());
            text.push('\n');
        }
        fs::write(path, text).unwrap();
    }

    #[test]
    fn append_then_read_after_cursor_returns_later_records() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let log = JsonlEventLog::new(dir.path());
        for seq in 1..=3 {
            log.append(record("I", seq)).unwrap();
        }
        let mode = fs::metadata(log.current_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o660);
        let cursor = EventCursor::new("I", 1);
        let page = log.read(Some(&cursor), None, None).unwrap();
        assert_eq!(
            page.records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(page.next_cursor, Some(EventCursor::new("I", 3)));
        assert_eq!(page.latest_cursor, Some(EventCursor::new("I", 3)));
        assert!(!page.truncated);
    }

    #[test]
    fn tail_returns_last_n_and_marks_truncated() {
        let log = InMemoryEventLog::new(200);
        for seq in 1..=150 {
            log.append(record("I", seq)).unwrap();
        }
        let page = log.read(None, Some(100), Some(100)).unwrap();
        assert_eq!(page.records.len(), 100);
        assert_eq!(page.records.first().unwrap().seq, 51);
        assert_eq!(page.records.last().unwrap().seq, 150);
        assert!(page.truncated);
        assert_eq!(page.next_cursor, Some(EventCursor::new("I", 150)));
    }

    #[test]
    fn after_and_tail_together_are_rejected() {
        let dir = tempdir().unwrap();
        let log = JsonlEventLog::new(dir.path());
        let error = log
            .read(Some(&EventCursor::new("I", 1)), Some(5), None)
            .unwrap_err();
        assert!(error.to_string().contains("mutually exclusive"));
    }

    #[test]
    fn unknown_cursor_is_cursor_expired_with_bounds() {
        let dir = tempdir().unwrap();
        let log = JsonlEventLog::new(dir.path());
        for seq in 1..=3 {
            log.append(record("I", seq)).unwrap();
        }
        let error = log
            .read(Some(&EventCursor::new("I", 99)), None, None)
            .unwrap_err();
        match &error {
            NodError::CursorExpired {
                earliest_cursor,
                latest_cursor,
                ..
            } => {
                assert_eq!(earliest_cursor.as_deref(), Some("I:1"));
                assert_eq!(latest_cursor.as_deref(), Some("I:3"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let api: ApiError = error.into();
        assert_eq!(api.body.code, "daemon.cursor_expired");
        assert_eq!(api.exit_code(), 2);
        assert_eq!(api.body.details.unwrap()["latest_cursor"], "I:3");
    }

    #[test]
    fn reads_merge_archives_oldest_to_newest_then_current() {
        let dir = tempdir().unwrap();
        let log = JsonlEventLog::new(dir.path());
        write_records(&log.archive_path(3), &[record("I", 1)]);
        write_records(&log.archive_path(2), &[record("I", 2)]);
        write_records(&log.archive_path(1), &[record("I", 3)]);
        write_records(&log.current_path(), &[record("I", 4)]);

        let page = log.read(None, None, None).unwrap();
        assert_eq!(
            page.records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(page.latest_cursor, Some(EventCursor::new("I", 4)));
    }

    #[test]
    fn rotation_keeps_three_bounded_archives() {
        let dir = tempdir().unwrap();
        let log = JsonlEventLog::with_max_bytes(dir.path(), 120);
        for seq in 1..=40 {
            log.append(record("I", seq)).unwrap();
        }
        assert!(log.current_path().exists());
        assert!(log.archive_path(1).exists());
        assert!(log.archive_path(2).exists());
        assert!(log.archive_path(3).exists());
        assert!(!log.archive_path(4).exists());

        let page = log.read(None, None, None).unwrap();
        assert!(!page.records.is_empty());
        let seqs: Vec<u64> = page.records.iter().map(|r| r.seq).collect();
        let mut sorted = seqs.clone();
        sorted.sort_unstable();
        assert_eq!(seqs, sorted, "journal order must stay monotonic");
        assert_eq!(seqs.last().copied(), Some(40));
    }

    #[test]
    fn corrupt_lines_are_skipped_without_losing_valid_records() {
        let dir = tempdir().unwrap();
        let log = JsonlEventLog::new(dir.path());
        let path = log.current_path();
        let text = format!(
            "{}\nnot json at all\n{}\n",
            serde_json::to_string(&record("I", 1)).unwrap(),
            serde_json::to_string(&record("I", 2)).unwrap()
        );
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, text).unwrap();
        let page = log.read(None, None, None).unwrap();
        assert_eq!(
            page.records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn ring_eviction_makes_old_cursor_expire() {
        let log = InMemoryEventLog::new(2);
        for seq in 1..=3 {
            log.append(record("I", seq)).unwrap();
        }
        let error = log
            .read(Some(&EventCursor::new("I", 1)), None, None)
            .unwrap_err();
        assert!(matches!(error, NodError::CursorExpired { .. }));
        let page = log
            .read(Some(&EventCursor::new("I", 2)), None, None)
            .unwrap();
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].seq, 3);
    }

    #[tokio::test]
    async fn broadcast_reports_lag_for_a_slow_subscriber() {
        let broadcast = TokioEventBroadcast::new(2);
        let mut subscription = broadcast.subscribe();
        for seq in 1..=3 {
            broadcast.publish(record("I", seq));
        }
        let item = subscription.recv().await.unwrap();
        assert_eq!(item, Err(EventSubscriptionError::Lagged));
    }
}
