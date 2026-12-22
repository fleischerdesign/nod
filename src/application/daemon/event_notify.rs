//! Asynchronous event notification hook for the daemon (P4).
//!
//! Each `EventRecord` is serialized as one JSON line and written to the stdin
//! of the configured shell command. Emission is non-blocking: records go
//! through a bounded queue and are dropped with a warning if the hook cannot
//! keep up. Hook failures are logged and never stop the daemon.

use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::domain::event::EventRecord;

/// Capacity of the bounded notification queue.
pub const EVENT_NOTIFY_QUEUE_CAPACITY: usize = 256;

/// Maximum time one hook invocation may take before it is killed.
const EVENT_NOTIFY_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounded asynchronous dispatcher for the `--event-notify` hook.
pub struct EventNotifier {
    sender: Mutex<Option<mpsc::Sender<EventRecord>>>,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl EventNotifier {
    /// Starts the background worker for `command`.
    pub fn spawn(command: impl Into<String>) -> Self {
        let command = command.into();
        let (sender, mut receiver) = mpsc::channel(EVENT_NOTIFY_QUEUE_CAPACITY);
        let worker = tokio::spawn(async move {
            while let Some(record) = receiver.recv().await {
                if let Err(error) = deliver(&command, &record).await {
                    tracing::warn!(%error, %command, "event notify hook failed");
                }
            }
        });
        Self {
            sender: Mutex::new(Some(sender)),
            worker: Mutex::new(Some(worker)),
        }
    }

    /// Enqueues one event record without blocking the event bus.
    pub fn enqueue(&self, record: EventRecord) {
        let sender = self
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(sender) = sender {
            if sender.try_send(record).is_err() {
                tracing::warn!("event notify queue is full or closed; dropping event notification");
            }
        }
    }

    /// Closes the queue, waits for queued notifications to be delivered and
    /// joins the background worker.
    pub async fn shutdown(&self) {
        let sender = self
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        drop(sender);
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(worker) = worker {
            let _ = worker.await;
        }
    }
}

async fn deliver(command: &str, record: &EventRecord) -> Result<(), String> {
    let mut payload = serde_json::to_string(record)
        .map_err(|error| format!("cannot serialize event record: {error}"))?;
    payload.push('\n');

    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("cannot start event notify hook '{command}': {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|error| format!("cannot write event notify hook '{command}': {error}"))?;
    }
    match tokio::time::timeout(EVENT_NOTIFY_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!(
            "event notify hook '{command}' exited with {status}"
        )),
        Ok(Err(error)) => Err(format!(
            "event notify hook '{command}' did not complete: {error}"
        )),
        Err(_) => {
            let _ = child.kill().await;
            Err(format!("event notify hook '{command}' timed out"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::event::Event;
    use crate::domain::time::from_unix_secs;
    use std::os::unix::fs::PermissionsExt;

    fn record(seq: u64, event: Event) -> EventRecord {
        EventRecord {
            instance_id: "instance".to_string(),
            seq,
            at: from_unix_secs(1_700_000_000 + seq),
            event,
        }
    }

    #[tokio::test]
    async fn shell_script_receives_one_json_line_per_event() {
        let dir = tempfile::tempdir().unwrap();
        let capture = dir.path().join("events.jsonl");
        let script = dir.path().join("capture.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ncat >> '{}'\n", capture.display()),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let notifier = EventNotifier::spawn(script.display().to_string());
        notifier.enqueue(record(1, Event::DaemonPaused {}));
        notifier.enqueue(record(
            2,
            Event::OperationStarted {
                run_id: crate::domain::event::RunId("run-1".to_string()),
                operation: "fleet_plan".to_string(),
                hosts: vec!["atlas".to_string()],
            },
        ));

        let mut contents = String::new();
        for _ in 0..200 {
            contents = std::fs::read_to_string(&capture).unwrap_or_default();
            if contents.lines().count() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let lines: Vec<EventRecord> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "captured: {contents}");
        assert_eq!(lines[0].seq, 1);
        assert_eq!(lines[0].event.kind(), "daemon_paused");
        assert_eq!(lines[1].seq, 2);
        assert_eq!(lines[1].event.kind(), "operation_started");
    }

    #[tokio::test]
    async fn failing_hook_does_not_panic_the_dispatcher() {
        let notifier = EventNotifier::spawn("exit 1");
        notifier.enqueue(record(1, Event::DaemonPaused {}));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
