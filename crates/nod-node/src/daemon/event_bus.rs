//! Event bus: assigns sequence numbers and timestamps, appends the journal,
//! broadcasts to live followers, updates the shared snapshot and serves the
//! follow algorithm (subscribe first, replay journal, dedupe, then live).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::{mpsc, watch};

use crate::daemon::event_notify::EventNotifier;
use crate::daemon::{EventSubscription, FollowCloseReason, FollowItem};
use nod_application::contract::ApiError;
use nod_domain::control::{Activity, CycleSnapshot, GateSnapshot, HostProgress, RuntimeSnapshot};
use nod_domain::deployment::DeploymentState;
use nod_domain::errors::NodError;
use nod_domain::event::{Event, EventCursor, EventRecord, EventsPage};
use nod_domain::ports::daemon_control::DaemonControlError;
use nod_domain::ports::events::{
    EventBroadcastPort, EventLogPort, EventSink, EventSubscriptionError, EventSubscriptionPort,
};
use nod_domain::sync::SyncHostResult;
use nod_domain::time::now;

/// Capacity of the per-subscription delivery channel.
const FOLLOW_CHANNEL_CAPACITY: usize = 256;

/// Live event bus bound into `AppContext` and used by the runtime.
pub struct EventBus {
    instance_id: String,
    seq: Mutex<u64>,
    log: Arc<dyn EventLogPort>,
    broadcast: Arc<dyn EventBroadcastPort>,
    snapshot: Arc<RwLock<RuntimeSnapshot>>,
    shutdown: watch::Sender<bool>,
    notify: Option<Arc<EventNotifier>>,
}

impl EventBus {
    /// Builds a bus for one daemon instance.
    pub fn new(
        instance_id: String,
        log: Arc<dyn EventLogPort>,
        broadcast: Arc<dyn EventBroadcastPort>,
        snapshot: Arc<RwLock<RuntimeSnapshot>>,
    ) -> Self {
        let (shutdown, _) = watch::channel(false);
        Self {
            instance_id,
            seq: Mutex::new(0),
            log,
            broadcast,
            snapshot,
            shutdown,
            notify: None,
        }
    }

    /// Binds the optional asynchronous event notification hook.
    pub fn with_notify(mut self, notifier: Arc<EventNotifier>) -> Self {
        self.notify = Some(notifier);
        self
    }

    /// Flushes the journal.
    pub fn flush(&self) -> Result<(), NodError> {
        self.log.flush()
    }

    /// Closes all active follow subscriptions with reason `shutdown`.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Drains and stops the optional asynchronous event notify hook.
    pub async fn shutdown_notifications(&self) {
        if let Some(notify) = &self.notify {
            notify.shutdown().await;
        }
    }

    /// Reads a page from the journal, mapping cursor expiry to the control
    /// error shape.
    pub fn read_page(
        &self,
        after: Option<&EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, DaemonControlError> {
        self.log.read(after, tail, limit).map_err(map_journal_error)
    }

    /// Starts a follow subscription.
    ///
    /// Subscribes to the broadcast first, replays the journal after `after`
    /// when given, deduplicates by `(instance_id, seq)`, then forwards live
    /// records. A lagged receiver closes with reason `lagged`; shutdown closes
    /// with reason `shutdown`.
    pub fn follow(
        &self,
        after: Option<EventCursor>,
    ) -> Result<EventSubscription, DaemonControlError> {
        let subscription_id = uuid::Uuid::new_v4().to_string();
        // Subscribe before replaying the journal so no live record is lost.
        let mut live = self.broadcast.subscribe();
        let replay = match &after {
            Some(cursor) => {
                self.log
                    .read(Some(cursor), None, None)
                    .map_err(map_journal_error)?
                    .records
            }
            None => Vec::new(),
        };
        let (tx, rx) = mpsc::channel(FOLLOW_CHANNEL_CAPACITY);
        let mut shutdown = self.shutdown.subscribe();

        tokio::spawn(async move {
            let mut seen: HashSet<(String, u64)> = HashSet::new();
            for record in replay {
                if !seen.insert((record.instance_id.clone(), record.seq)) {
                    continue;
                }
                if tx.send(FollowItem::Event(record)).await.is_err() {
                    return;
                }
            }

            loop {
                if *shutdown.borrow() {
                    let reason = close_after_drain(&mut live, &mut seen, &tx).await;
                    let _ = tx.send(FollowItem::Closed(reason)).await;
                    return;
                }
                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            let reason = close_after_drain(&mut live, &mut seen, &tx).await;
                            let _ = tx.send(FollowItem::Closed(reason)).await;
                            return;
                        }
                    }
                    item = live.recv() => match item {
                        Some(Ok(record)) => {
                            if seen.insert((record.instance_id.clone(), record.seq))
                                && tx.send(FollowItem::Event(record)).await.is_err()
                            {
                                return;
                            }
                        }
                        Some(Err(EventSubscriptionError::Lagged)) => {
                            let _ = tx.send(FollowItem::Closed(FollowCloseReason::Lagged)).await;
                            return;
                        }
                        None => {
                            let reason = close_after_drain(&mut live, &mut seen, &tx).await;
                            let _ = tx.send(FollowItem::Closed(reason)).await;
                            return;
                        }
                    }
                }
            }
        });

        Ok(EventSubscription {
            subscription_id,
            receiver: rx,
        })
    }

    fn apply_to_snapshot(&self, record: &EventRecord) {
        let mut snapshot = match self.snapshot.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        snapshot.metrics.events_emitted = snapshot.metrics.events_emitted.saturating_add(1);
        let activity = snapshot.activity.clone();
        match &record.event {
            Event::CycleStarted { cycle_id, trigger } => {
                snapshot.metrics.cycles_started = snapshot.metrics.cycles_started.saturating_add(1);
                if let Activity::Sweep {
                    started_at, hosts, ..
                } = activity
                {
                    snapshot.activity = Activity::Sweep {
                        started_at,
                        trigger: *trigger,
                        cycle_id: Some(cycle_id.clone()),
                        hosts,
                    };
                }
            }
            Event::DeploymentStarted {
                run_id,
                hosts: deployed_hosts,
                ..
            } => {
                if let Activity::Sweep {
                    started_at,
                    trigger,
                    cycle_id,
                    ..
                } = activity
                {
                    let matches = cycle_id
                        .as_ref()
                        .map(|current| current.as_str() == run_id.as_str())
                        .unwrap_or(true);
                    if matches {
                        snapshot.activity = Activity::Sweep {
                            started_at,
                            trigger,
                            cycle_id,
                            hosts: deployed_hosts
                                .iter()
                                .map(|host| HostProgress {
                                    host: host.clone(),
                                    state: DeploymentState::Prepared,
                                    detail: None,
                                })
                                .collect(),
                        };
                    }
                }
            }
            Event::HostStateChanged {
                run_id,
                host,
                state,
            } => {
                if let Activity::Sweep {
                    started_at,
                    trigger,
                    cycle_id,
                    hosts,
                } = activity
                {
                    let matches = cycle_id
                        .as_ref()
                        .map(|current| current.as_str() == run_id.as_str())
                        .unwrap_or(true);
                    if matches {
                        let mut hosts = hosts;
                        if let Some(entry) = hosts.iter_mut().find(|entry| entry.host == *host) {
                            entry.state = state.clone();
                        } else {
                            hosts.push(HostProgress {
                                host: host.clone(),
                                state: state.clone(),
                                detail: None,
                            });
                        }
                        snapshot.activity = Activity::Sweep {
                            started_at,
                            trigger,
                            cycle_id,
                            hosts,
                        };
                    }
                }
            }
            Event::DeploymentFinished {
                run_id, outcomes, ..
            } => {
                if let Activity::Sweep {
                    started_at,
                    trigger,
                    cycle_id,
                    hosts,
                } = activity
                {
                    let matches = cycle_id
                        .as_ref()
                        .map(|current| current.as_str() == run_id.as_str())
                        .unwrap_or(true);
                    if matches {
                        let mut hosts = hosts;
                        for outcome in outcomes {
                            if let Some(entry) =
                                hosts.iter_mut().find(|entry| entry.host == outcome.host)
                            {
                                entry.state = outcome.state.clone();
                                entry.detail = outcome.failure.clone();
                            } else {
                                hosts.push(HostProgress {
                                    host: outcome.host.clone(),
                                    state: outcome.state.clone(),
                                    detail: outcome.failure.clone(),
                                });
                            }
                        }
                        snapshot.activity = Activity::Sweep {
                            started_at,
                            trigger,
                            cycle_id,
                            hosts,
                        };
                    }
                }
            }
            Event::CycleFinished { cycle_id, report } => {
                snapshot.metrics.cycles_finished =
                    snapshot.metrics.cycles_finished.saturating_add(1);
                let failed = report.error.is_some()
                    || report.hosts.iter().any(|host| host.result.is_failure());
                if failed {
                    snapshot.metrics.cycles_failed =
                        snapshot.metrics.cycles_failed.saturating_add(1);
                }
                if let Some(total_ms) = report.total_ms {
                    snapshot.metrics.last_cycle_duration_ms = Some(total_ms);
                }
                for host in &report.hosts {
                    match host.result {
                        SyncHostResult::Deployed => {
                            snapshot.metrics.hosts_deployed =
                                snapshot.metrics.hosts_deployed.saturating_add(1);
                        }
                        SyncHostResult::RolledBack => {
                            snapshot.metrics.hosts_rolled_back =
                                snapshot.metrics.hosts_rolled_back.saturating_add(1);
                        }
                        SyncHostResult::Failed => {
                            snapshot.metrics.hosts_failed =
                                snapshot.metrics.hosts_failed.saturating_add(1);
                        }
                        SyncHostResult::Unreachable => {
                            snapshot.metrics.hosts_unreachable =
                                snapshot.metrics.hosts_unreachable.saturating_add(1);
                        }
                        SyncHostResult::Unchanged | SyncHostResult::Skipped => {}
                    }
                }
                if let Activity::Sweep {
                    started_at,
                    trigger,
                    cycle_id: activity_cycle,
                    hosts,
                } = activity
                {
                    let matches = activity_cycle
                        .as_ref()
                        .map(|current| current == cycle_id)
                        .unwrap_or(true);
                    if matches {
                        snapshot.last_cycle = Some(CycleSnapshot {
                            cycle_id: cycle_id.clone(),
                            trigger,
                            started_at,
                            finished_at: record.at,
                            report: report.clone(),
                        });
                        let mut hosts = hosts;
                        for host in &report.hosts {
                            let state = match host.result {
                                SyncHostResult::Deployed | SyncHostResult::Unchanged => {
                                    DeploymentState::Completed
                                }
                                SyncHostResult::RolledBack => DeploymentState::RolledBack,
                                SyncHostResult::Failed => DeploymentState::Failed,
                                SyncHostResult::Unreachable | SyncHostResult::Skipped => continue,
                            };
                            if let Some(entry) =
                                hosts.iter_mut().find(|entry| entry.host == host.host)
                            {
                                entry.state = state;
                                entry.detail = host.detail.clone();
                            } else {
                                hosts.push(HostProgress {
                                    host: host.host.clone(),
                                    state,
                                    detail: host.detail.clone(),
                                });
                            }
                        }
                        snapshot.activity = Activity::Sweep {
                            started_at,
                            trigger,
                            cycle_id: activity_cycle,
                            hosts,
                        };
                    }
                }
            }
            Event::GateHeadChanged { head, .. } => {
                snapshot.last_gate = Some(GateSnapshot {
                    observed_at: record.at,
                    head: head.clone(),
                });
            }
            Event::GateEvaluated { passed, .. } => {
                snapshot.metrics.gate_checks = snapshot.metrics.gate_checks.saturating_add(1);
                if !passed {
                    snapshot.metrics.gate_failures =
                        snapshot.metrics.gate_failures.saturating_add(1);
                }
            }
            Event::IntegrationFinished { outcome, .. } => {
                snapshot.metrics.integration_runs =
                    snapshot.metrics.integration_runs.saturating_add(1);
                if *outcome == nod_domain::control::IntegrationRunOutcome::Failed {
                    snapshot.metrics.integration_failures =
                        snapshot.metrics.integration_failures.saturating_add(1);
                }
            }
            Event::GitOpsPermitSent { .. } => {
                snapshot.metrics.permits_sent = snapshot.metrics.permits_sent.saturating_add(1);
            }
            Event::GitOpsPermitAccepted { .. } => {
                snapshot.metrics.permits_accepted =
                    snapshot.metrics.permits_accepted.saturating_add(1);
            }
            Event::GitOpsPermitRejected { .. } => {
                snapshot.metrics.permits_rejected =
                    snapshot.metrics.permits_rejected.saturating_add(1);
            }
            Event::GitOpsPermitExecuted { ok, verdict, .. } => {
                if *ok {
                    snapshot.metrics.permits_executed =
                        snapshot.metrics.permits_executed.saturating_add(1);
                } else {
                    snapshot.metrics.permits_failed =
                        snapshot.metrics.permits_failed.saturating_add(1);
                }
                if let Some(verdict) = verdict {
                    snapshot.metrics.pull_health_verdicts.record(verdict);
                }
            }
            Event::ReleaseAuthorizationAccepted { release, .. } => {
                snapshot.metrics.release_authorizations_accepted = snapshot
                    .metrics
                    .release_authorizations_accepted
                    .saturating_add(1);
                if *release > snapshot.metrics.release_authorization_highest_release {
                    snapshot.metrics.release_authorization_highest_release = *release;
                }
            }
            Event::ReleaseAuthorizationRejected { .. } => {
                snapshot.metrics.release_authorizations_rejected = snapshot
                    .metrics
                    .release_authorizations_rejected
                    .saturating_add(1);
            }
            Event::PullLocalRollback { outcome, .. } => {
                snapshot.metrics.pull_local_rollbacks.record(outcome);
            }
            Event::BootFallback { .. } => {
                snapshot.metrics.boot_fallbacks = snapshot.metrics.boot_fallbacks.saturating_add(1);
            }
            Event::RolloutResumed { .. } => {
                snapshot.metrics.rollout_resumes =
                    snapshot.metrics.rollout_resumes.saturating_add(1);
            }
            Event::RolloutReset { .. } => {
                snapshot.metrics.rollout_resets = snapshot.metrics.rollout_resets.saturating_add(1);
            }
            Event::BuildCampaignPlanned { .. } => {
                snapshot.metrics.build_campaigns_planned =
                    snapshot.metrics.build_campaigns_planned.saturating_add(1);
            }
            Event::BuildCampaignStarted { .. } => {
                snapshot.metrics.build_campaigns_started =
                    snapshot.metrics.build_campaigns_started.saturating_add(1);
            }
            Event::BuildCampaignResumed { .. } => {
                snapshot.metrics.build_campaigns_resumed =
                    snapshot.metrics.build_campaigns_resumed.saturating_add(1);
            }
            Event::BuildCampaignCompleted { .. } => {
                snapshot.metrics.build_campaigns_completed =
                    snapshot.metrics.build_campaigns_completed.saturating_add(1);
            }
            Event::BuildCampaignFailed { .. } => {
                snapshot.metrics.build_campaigns_failed =
                    snapshot.metrics.build_campaigns_failed.saturating_add(1);
            }
            Event::BuildCampaignCancelled { .. } => {
                snapshot.metrics.build_campaigns_cancelled =
                    snapshot.metrics.build_campaigns_cancelled.saturating_add(1);
            }
            Event::BuildLeaseIssued { .. } => {
                snapshot.metrics.build_leases_issued =
                    snapshot.metrics.build_leases_issued.saturating_add(1);
                if let Some(build) = &mut snapshot.build {
                    build.active_leases = build.active_leases.saturating_add(1);
                    snapshot.metrics.build_active_leases = build.active_leases;
                }
            }
            Event::BuildLeaseAccepted { .. } => {
                snapshot.metrics.build_leases_accepted =
                    snapshot.metrics.build_leases_accepted.saturating_add(1);
            }
            Event::BuildLeaseRejected { .. } => {
                snapshot.metrics.build_leases_rejected =
                    snapshot.metrics.build_leases_rejected.saturating_add(1);
            }
            Event::BuildLeaseExpired { .. } => {
                snapshot.metrics.build_leases_expired =
                    snapshot.metrics.build_leases_expired.saturating_add(1);
                if let Some(build) = &mut snapshot.build {
                    build.active_leases = build.active_leases.saturating_sub(1);
                    snapshot.metrics.build_active_leases = build.active_leases;
                }
            }
            Event::BuildLeaseCancelled { .. } => {
                snapshot.metrics.build_leases_cancelled =
                    snapshot.metrics.build_leases_cancelled.saturating_add(1);
            }
            Event::BuildStepAssigned { .. }
            | Event::BuildStepReady { .. }
            | Event::BuildStepQueued { .. } => {
                snapshot.metrics.build_queue_depth =
                    snapshot.metrics.build_queue_depth.saturating_add(1);
            }
            Event::BuildStepRunning { .. } => {
                snapshot.metrics.build_active_steps =
                    snapshot.metrics.build_active_steps.saturating_add(1);
            }
            Event::BuildStepCached { .. } => {
                snapshot.metrics.build_steps_cached =
                    snapshot.metrics.build_steps_cached.saturating_add(1);
            }
            Event::BuildStepVerified { verified, .. } => {
                if *verified {
                    snapshot.metrics.build_steps_verified =
                        snapshot.metrics.build_steps_verified.saturating_add(1);
                }
            }
            Event::BuildStepCompleted { .. } => {
                snapshot.metrics.build_steps_completed =
                    snapshot.metrics.build_steps_completed.saturating_add(1);
                snapshot.metrics.build_active_steps =
                    snapshot.metrics.build_active_steps.saturating_sub(1);
                snapshot.metrics.build_queue_depth =
                    snapshot.metrics.build_queue_depth.saturating_sub(1);
            }
            Event::BuildStepFailed { .. } => {
                snapshot.metrics.build_steps_failed =
                    snapshot.metrics.build_steps_failed.saturating_add(1);
                snapshot.metrics.build_active_steps =
                    snapshot.metrics.build_active_steps.saturating_sub(1);
            }
            Event::BuildStepRetried { .. } => {
                snapshot.metrics.build_retries = snapshot.metrics.build_retries.saturating_add(1);
            }
            Event::BuildPlanFallback { .. } => {
                snapshot.metrics.build_fallbacks =
                    snapshot.metrics.build_fallbacks.saturating_add(1);
            }
            Event::BuildVerificationFailed { .. } => {
                snapshot.metrics.build_verification_failures = snapshot
                    .metrics
                    .build_verification_failures
                    .saturating_add(1);
            }
            Event::StorePathPullCompleted {
                paths_total,
                paths_imported,
                paths_already_present,
                bytes_missing,
                bytes_downloaded,
                chunks_downloaded,
                chunks_reused,
                ..
            } => {
                let metrics = &mut snapshot.metrics.store_distribution;
                metrics.pulls_completed = metrics.pulls_completed.saturating_add(1);
                metrics.paths_total = metrics.paths_total.saturating_add(*paths_total);
                metrics.paths_imported = metrics.paths_imported.saturating_add(*paths_imported);
                metrics.paths_already_present = metrics
                    .paths_already_present
                    .saturating_add(*paths_already_present);
                metrics.bytes_missing = metrics.bytes_missing.saturating_add(*bytes_missing);
                metrics.bytes_downloaded =
                    metrics.bytes_downloaded.saturating_add(*bytes_downloaded);
                metrics.chunks_downloaded =
                    metrics.chunks_downloaded.saturating_add(*chunks_downloaded);
                metrics.chunks_reused = metrics.chunks_reused.saturating_add(*chunks_reused);
            }
            Event::StorePathPullFailed { .. } => {
                let metrics = &mut snapshot.metrics.store_distribution;
                metrics.pulls_failed = metrics.pulls_failed.saturating_add(1);
            }
            Event::StorePathServed { bytes, .. } => {
                let metrics = &mut snapshot.metrics.store_distribution;
                metrics.served_requests = metrics.served_requests.saturating_add(1);
                metrics.served_bytes = metrics.served_bytes.saturating_add(*bytes);
            }
            Event::StorePathDenied { .. } => {
                let metrics = &mut snapshot.metrics.store_distribution;
                metrics.denied = metrics.denied.saturating_add(1);
            }
            Event::StorePathPublicationChanged {
                published: true, ..
            } => {
                let metrics = &mut snapshot.metrics.store_distribution;
                metrics.publications = metrics.publications.saturating_add(1);
            }
            Event::StorePathSourceQuarantined { .. } => {
                let metrics = &mut snapshot.metrics.store_distribution;
                metrics.quarantines = metrics.quarantines.saturating_add(1);
            }
            Event::StorePathFallback { .. } => {
                let metrics = &mut snapshot.metrics.store_distribution;
                metrics.fallbacks = metrics.fallbacks.saturating_add(1);
            }
            _ => {}
        }
    }
}

impl EventSink for EventBus {
    fn emit(&self, event: Event) {
        let mut seq = match self.seq.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *seq += 1;
        let record = EventRecord {
            instance_id: self.instance_id.clone(),
            seq: *seq,
            at: now(),
            event,
        };
        if let Err(error) = self.log.append(record.clone()) {
            tracing::warn!(%error, seq = record.seq, "failed to append event to journal");
        }
        if let Some(notify) = &self.notify {
            notify.enqueue(record.clone());
        }
        self.apply_to_snapshot(&record);
        self.broadcast.publish(record);
    }
}

/// Drains records that were broadcast before the subscription closed, so a
/// shutdown never drops the final `daemon_stopped` event.
async fn close_after_drain(
    live: &mut Box<dyn EventSubscriptionPort>,
    seen: &mut HashSet<(String, u64)>,
    tx: &mpsc::Sender<FollowItem>,
) -> FollowCloseReason {
    loop {
        match live.try_recv() {
            Some(Ok(record)) => {
                if seen.insert((record.instance_id.clone(), record.seq))
                    && tx.send(FollowItem::Event(record)).await.is_err()
                {
                    return FollowCloseReason::Shutdown;
                }
            }
            Some(Err(EventSubscriptionError::Lagged)) => return FollowCloseReason::Lagged,
            None => return FollowCloseReason::Shutdown,
        }
    }
}

fn map_journal_error(error: NodError) -> DaemonControlError {
    match error {
        NodError::CursorExpired {
            detail,
            earliest_cursor,
            latest_cursor,
        } => {
            let mut details = serde_json::Map::new();
            if let Some(earliest) = earliest_cursor {
                details.insert(
                    "earliest_cursor".into(),
                    serde_json::Value::String(earliest),
                );
            }
            if let Some(latest) = latest_cursor {
                details.insert("latest_cursor".into(), serde_json::Value::String(latest));
            }
            DaemonControlError::CursorExpired {
                detail,
                details: if details.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Object(details))
                },
            }
        }
        NodError::Config { detail } if detail.contains("mutually exclusive") => {
            DaemonControlError::InvalidInput(detail)
        }
        other => DaemonControlError::Internal(other.to_string()),
    }
}

/// Converts a control error into the machine error body shape (used by the
/// transport in Phase B).
pub fn control_error_body(error: &DaemonControlError) -> ApiError {
    ApiError::from(error.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::FollowItem;
    use nod_domain::control::{
        Activity, CycleSnapshot, Lifecycle, RuntimeSnapshot, ScheduleSnapshot, ScopeSummary,
        TriggerKind,
    };
    use nod_domain::deployment::{DeploymentState, HostOutcomeDto};
    use nod_domain::event::{CycleId, Event, RunId};
    use nod_domain::ports::events::EventSubscriptionPort;
    use nod_domain::sync::{SyncHostReport, SyncHostResult, SyncReport};
    use nod_domain::time::from_unix_secs;
    use std::sync::Mutex;

    struct TestLog {
        records: Mutex<Vec<EventRecord>>,
        fail_append: std::sync::atomic::AtomicBool,
    }

    impl TestLog {
        fn new() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                fail_append: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn push(&self, record: EventRecord) {
            self.records.lock().unwrap().push(record);
        }
    }

    impl EventLogPort for TestLog {
        fn append(&self, record: EventRecord) -> Result<(), NodError> {
            if self.fail_append.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(NodError::config("disk full"));
            }
            self.records.lock().unwrap().push(record);
            Ok(())
        }

        fn read(
            &self,
            after: Option<&EventCursor>,
            tail: Option<u32>,
            limit: Option<u32>,
        ) -> Result<EventsPage, NodError> {
            let records = self.records.lock().unwrap().clone();
            let latest = records
                .last()
                .map(|r| EventCursor::new(r.instance_id.clone(), r.seq));
            let mut selected = if let Some(cursor) = after {
                let Some(pos) = records
                    .iter()
                    .position(|r| r.instance_id == cursor.instance_id && r.seq == cursor.seq)
                else {
                    let earliest = records
                        .first()
                        .map(|r| EventCursor::new(r.instance_id.clone(), r.seq));
                    return Err(NodError::cursor_expired(
                        "missing cursor",
                        earliest.map(|c| c.to_string()),
                        latest.map(|c| c.to_string()),
                    ));
                };
                records[pos + 1..].to_vec()
            } else {
                let tail = tail.map(|t| t as usize).unwrap_or(records.len());
                let start = records.len().saturating_sub(tail);
                records[start..].to_vec()
            };
            let mut truncated = after.is_none() && selected.len() < records.len();
            if let Some(limit) = limit {
                if selected.len() > limit as usize {
                    selected.truncate(limit as usize);
                    truncated = true;
                }
            }
            let next = selected
                .last()
                .map(|r| EventCursor::new(r.instance_id.clone(), r.seq));
            Ok(EventsPage {
                records: selected,
                next_cursor: next,
                latest_cursor: latest,
                truncated,
            })
        }
    }

    struct TestBroadcast {
        sender: tokio::sync::broadcast::Sender<EventRecord>,
    }

    impl TestBroadcast {
        fn new(capacity: usize) -> Self {
            let (sender, _) = tokio::sync::broadcast::channel(capacity.max(1));
            Self { sender }
        }
    }

    struct TestSubscription {
        receiver: tokio::sync::broadcast::Receiver<EventRecord>,
    }

    #[async_trait::async_trait]
    impl EventSubscriptionPort for TestSubscription {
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

    impl EventBroadcastPort for TestBroadcast {
        fn publish(&self, record: EventRecord) {
            let _ = self.sender.send(record);
        }

        fn subscribe(&self) -> Box<dyn EventSubscriptionPort> {
            Box::new(TestSubscription {
                receiver: self.sender.subscribe(),
            })
        }
    }

    fn snapshot() -> Arc<RwLock<RuntimeSnapshot>> {
        Arc::new(RwLock::new(RuntimeSnapshot {
            schema_version: 1,
            instance_id: "NEW".to_string(),
            pid: 1,
            version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: from_unix_secs(1_700_000_000),
            lifecycle: Lifecycle::Running,
            paused: false,
            activity: Activity::Sweep {
                started_at: from_unix_secs(1_700_000_000),
                trigger: TriggerKind::Schedule,
                cycle_id: None,
                hosts: Vec::new(),
            },
            schedule: Some(ScheduleSnapshot {
                next_sweep_at: None,
                next_gate_at: None,
                interval_secs: 60,
                gate_interval_secs: 15,
                backoff_until: None,
                backoff_rev: None,
            }),
            integrations: Vec::new(),
            last_cycle: None,
            pending_trigger: None,
            last_gate: None,
            metrics: nod_domain::control::RuntimeMetrics::default(),
            scope: Some(ScopeSummary::default()),
            repo: Some("origin/main".to_string()),
            branch: Some("main".to_string()),
            flake_path: Some("/flake".to_string()),
            state_dir: "/var/lib/nod".to_string(),
            workers: Default::default(),
            rollout: None,
            pull: None,
            build: None,
            node_descriptor: Default::default(),
        }))
    }

    fn old_record(instance: &str, seq: u64) -> EventRecord {
        EventRecord {
            instance_id: instance.to_string(),
            seq,
            at: from_unix_secs(1_700_000_000 + seq),
            event: Event::DaemonPaused {},
        }
    }

    fn bus_with(
        log: Arc<TestLog>,
        broadcast: Arc<TestBroadcast>,
        snapshot: Arc<RwLock<RuntimeSnapshot>>,
    ) -> Arc<EventBus> {
        Arc::new(EventBus::new("NEW".to_string(), log, broadcast, snapshot))
    }

    #[tokio::test]
    async fn emit_assigns_monotonic_seq_and_appends_journal() {
        let log = Arc::new(TestLog::new());
        let broadcast = Arc::new(TestBroadcast::new(16));
        let snapshot = snapshot();
        let bus = bus_with(log.clone(), broadcast, snapshot.clone());
        bus.emit(Event::DaemonPaused {});
        bus.emit(Event::DaemonResumed {});
        let records = log.records.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].instance_id, "NEW");
        assert_eq!(records[0].seq, 1);
        assert_eq!(records[1].seq, 2);
        assert!(records[0].at.timestamp() > 0);
    }

    #[tokio::test]
    async fn journal_append_failure_is_not_fatal() {
        let log = Arc::new(TestLog::new());
        log.fail_append
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let broadcast = Arc::new(TestBroadcast::new(16));
        let snapshot = snapshot();
        let bus = bus_with(log.clone(), broadcast.clone(), snapshot);
        let mut live = broadcast.subscribe();
        bus.emit(Event::DaemonPaused {});
        assert!(log.records.lock().unwrap().is_empty());
        let record = live
            .recv()
            .await
            .unwrap()
            .expect("a live record is delivered");
        assert_eq!(record.seq, 1);
    }

    #[tokio::test]
    async fn follow_replays_journal_then_live_and_dedupes() {
        let log = Arc::new(TestLog::new());
        log.push(old_record("OLD", 1));
        log.push(old_record("OLD", 2));
        log.push(old_record("OLD", 3));
        log.push(old_record("NEW", 1));
        let broadcast = Arc::new(TestBroadcast::new(16));
        let snapshot = snapshot();
        let bus = bus_with(log, broadcast, snapshot);

        let mut subscription = bus.follow(Some(EventCursor::new("OLD", 2))).unwrap();
        // Emits NEW:1 (duplicate of the replayed record) and NEW:2.
        bus.emit(Event::DaemonPaused {});
        bus.emit(Event::DaemonResumed {});

        let first = subscription.recv().await.unwrap();
        let second = subscription.recv().await.unwrap();
        let third = subscription.recv().await.unwrap();
        assert!(
            matches!(&first, FollowItem::Event(record) if record.instance_id == "OLD" && record.seq == 3)
        );
        assert!(
            matches!(&second, FollowItem::Event(record) if record.instance_id == "NEW" && record.seq == 1)
        );
        assert!(
            matches!(&third, FollowItem::Event(record) if record.instance_id == "NEW" && record.seq == 2)
        );

        bus.shutdown();
        let closed = tokio::time::timeout(std::time::Duration::from_secs(1), subscription.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed, FollowItem::Closed(FollowCloseReason::Shutdown));
    }

    #[tokio::test]
    async fn follow_closes_with_lagged_when_broadcast_overflows() {
        let log = Arc::new(TestLog::new());
        let broadcast = Arc::new(TestBroadcast::new(1));
        let snapshot = snapshot();
        let bus = bus_with(log, broadcast, snapshot);
        let mut subscription = bus.follow(None).unwrap();
        for _ in 0..10 {
            bus.emit(Event::DaemonPaused {});
        }
        let item = tokio::time::timeout(std::time::Duration::from_secs(1), subscription.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item, FollowItem::Closed(FollowCloseReason::Lagged));
    }

    #[tokio::test]
    async fn follow_unknown_cursor_is_cursor_expired() {
        let log = Arc::new(TestLog::new());
        log.push(old_record("OLD", 1));
        let broadcast = Arc::new(TestBroadcast::new(16));
        let bus = bus_with(log, broadcast, snapshot());
        let error = match bus.follow(Some(EventCursor::new("missing", 9))) {
            Ok(_) => panic!("missing cursor should fail"),
            Err(error) => error,
        };
        match error {
            DaemonControlError::CursorExpired { details, .. } => {
                let details = details.unwrap();
                assert_eq!(details["earliest_cursor"], "OLD:1");
                assert_eq!(details["latest_cursor"], "OLD:1");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn event_bus_updates_pull_and_rollout_metrics() {
        let log = Arc::new(TestLog::new());
        let broadcast = Arc::new(TestBroadcast::new(16));
        let snapshot = snapshot();
        let bus = bus_with(log, broadcast, snapshot.clone());
        bus.emit(Event::GitOpsPermitSent {
            permit_id: "p-1".into(),
            target: "target-a".into(),
            action: "switch".into(),
            sequence: 1,
            authority_epoch: 1,
            plan_hash: "sha256:plan".into(),
        });
        bus.emit(Event::GitOpsPermitAccepted {
            permit_id: "p-1".into(),
            target: "target-a".into(),
            action: "switch".into(),
            sequence: 1,
            authority_epoch: 1,
            plan_hash: "sha256:plan".into(),
        });
        bus.emit(Event::GitOpsPermitRejected {
            permit_id: "p-2".into(),
            target: Some("target-a".into()),
            code: "gitops.permit_stale_sequence".into(),
            detail: "stale".into(),
        });
        bus.emit(Event::GitOpsPermitExecuted {
            permit_id: "p-1".into(),
            target: "target-a".into(),
            action: "switch".into(),
            sequence: 1,
            authority_epoch: 1,
            plan_hash: "sha256:plan".into(),
            ok: true,
            detail: None,
            verdict: Some("healthy".into()),
        });
        bus.emit(Event::GitOpsPermitExecuted {
            permit_id: "p-3".into(),
            target: "target-a".into(),
            action: "switch".into(),
            sequence: 2,
            authority_epoch: 1,
            plan_hash: "sha256:plan".into(),
            ok: false,
            detail: Some("failed".into()),
            verdict: Some("degraded".into()),
        });
        bus.emit(Event::PullLocalRollback {
            permit_id: "p-3".into(),
            target: "target-a".into(),
            outcome: "succeeded".into(),
            reason_code: None,
        });
        bus.emit(Event::RolloutResumed {
            revision: "abc".into(),
            plan_hash: "sha256:plan".into(),
            authority_epoch: 1,
            phase: "activating".into(),
            wave_index: 1,
        });
        bus.emit(Event::RolloutReset {
            code: "gitops.plan_changed".into(),
            previous_revision: Some("abc".into()),
            previous_plan_hash: Some("sha256:plan".into()),
            revision: Some("def".into()),
            plan_hash: Some("sha256:other".into()),
            detail: "changed".into(),
        });
        let current = snapshot.read().unwrap();
        let metrics = &current.metrics;
        assert_eq!(metrics.permits_sent, 1);
        assert_eq!(metrics.permits_accepted, 1);
        assert_eq!(metrics.permits_rejected, 1);
        assert_eq!(metrics.permits_executed, 1);
        assert_eq!(metrics.permits_failed, 1);
        assert_eq!(metrics.pull_health_verdicts.healthy, 1);
        assert_eq!(metrics.pull_health_verdicts.degraded, 1);
        assert_eq!(metrics.pull_local_rollbacks.succeeded, 1);
        assert_eq!(metrics.rollout_resumes, 1);
        assert_eq!(metrics.rollout_resets, 1);
        assert_eq!(metrics.events_emitted, 8);
    }

    #[test]
    fn release_authorization_events_update_metrics_without_host_labels() {
        let log = Arc::new(TestLog::new());
        let broadcast = Arc::new(TestBroadcast::new(16));
        let snapshot_state = snapshot();
        let bus = bus_with(log, broadcast, snapshot_state.clone());
        bus.emit(Event::ReleaseAuthorizationAccepted {
            authorization_id: "auth-1".into(),
            release: 5,
            signer: "a".repeat(64),
            authorization_digest: "b".repeat(64),
            permit_id: "p-1".into(),
            target: "target-a".into(),
        });
        bus.emit(Event::ReleaseAuthorizationAccepted {
            authorization_id: "auth-2".into(),
            release: 3,
            signer: "a".repeat(64),
            authorization_digest: "c".repeat(64),
            permit_id: "p-2".into(),
            target: "target-a".into(),
        });
        bus.emit(Event::ReleaseAuthorizationRejected {
            permit_id: "p-3".into(),
            target: Some("target-a".into()),
            code: "authorization.expired".into(),
            detail: "expired".into(),
        });
        let current = snapshot_state.read().unwrap();
        let metrics = &current.metrics;
        assert_eq!(metrics.release_authorizations_accepted, 2);
        assert_eq!(metrics.release_authorizations_rejected, 1);
        assert_eq!(metrics.release_authorization_highest_release, 5);
    }

    #[tokio::test]
    async fn event_bus_updates_store_distribution_metrics() {
        let log = Arc::new(TestLog::new());
        let broadcast = Arc::new(TestBroadcast::new(16));
        let snapshot = snapshot();
        let bus = bus_with(log, broadcast, snapshot.clone());
        bus.emit(Event::StorePathPullCompleted {
            root_hash: "a".repeat(64),
            closure_digest: "b".repeat(64),
            source_node_id: None,
            paths_total: 5,
            paths_missing: 3,
            paths_imported: 3,
            paths_already_present: 2,
            bytes_missing: 1000,
            bytes_downloaded: 900,
            chunks_downloaded: 4,
            chunks_reused: 1,
            idempotent_replay: false,
        });
        bus.emit(Event::StorePathPullFailed {
            root_hash: "c".repeat(64),
            closure_digest: None,
            code: "store.unavailable".into(),
            reason: None,
        });
        bus.emit(Event::StorePathServed {
            scope: "core".into(),
            store_path_hash: Some("d".repeat(64)),
            chunks: 2,
            bytes: 512,
        });
        bus.emit(Event::StorePathDenied {
            peer_node_id: "e".repeat(64),
            scope: "core".into(),
            reason: "peer_not_granted".into(),
        });
        bus.emit(Event::StorePathPublicationChanged {
            root_hash: "f".repeat(64),
            closure_digest: "b".repeat(64),
            published: true,
            reason: Some("published".into()),
        });
        bus.emit(Event::StorePathPublicationChanged {
            root_hash: "f".repeat(64),
            closure_digest: "b".repeat(64),
            published: false,
            reason: Some("unpublished".into()),
        });
        bus.emit(Event::StorePathSourceQuarantined {
            peer_node_id: "e".repeat(64),
            reason: "store.hash_mismatch".into(),
        });
        bus.emit(Event::StorePathFallback {
            reason: "store.unavailable".into(),
        });
        let current = snapshot.read().unwrap();
        let metrics = &current.metrics.store_distribution;
        assert_eq!(metrics.pulls_completed, 1);
        assert_eq!(metrics.pulls_failed, 1);
        assert_eq!(metrics.paths_total, 5);
        assert_eq!(metrics.paths_imported, 3);
        assert_eq!(metrics.paths_already_present, 2);
        assert_eq!(metrics.bytes_missing, 1000);
        assert_eq!(metrics.bytes_downloaded, 900);
        assert_eq!(metrics.chunks_downloaded, 4);
        assert_eq!(metrics.chunks_reused, 1);
        assert_eq!(metrics.served_requests, 1);
        assert_eq!(metrics.served_bytes, 512);
        assert_eq!(metrics.denied, 1);
        assert_eq!(metrics.publications, 1);
        assert_eq!(metrics.quarantines, 1);
        assert_eq!(metrics.fallbacks, 1);
        assert_eq!(current.metrics.events_emitted, 8);
    }

    #[tokio::test]
    async fn event_bus_updates_runtime_metrics_from_events() {
        let log = Arc::new(TestLog::new());
        let broadcast = Arc::new(TestBroadcast::new(16));
        let snapshot = snapshot();
        let bus = bus_with(log, broadcast, snapshot.clone());
        let report = SyncReport {
            revision: "abc".to_string(),
            previous_revision: None,
            applied: false,
            verified: false,
            hosts: vec![
                SyncHostReport::new("a", SyncHostResult::Deployed),
                SyncHostReport::new("b", SyncHostResult::RolledBack),
                SyncHostReport::new("c", SyncHostResult::Failed),
                SyncHostReport::new("d", SyncHostResult::Unreachable),
            ],
            refused: None,
            error: Some("one host failed".to_string()),
            backoff_secs: 60,
            plan: Vec::new(),
            plan_hash: None,
            gitops_plan: None,
            integrations: Default::default(),
            fetch_ms: Some(10),
            evaluate_ms: Some(20),
            deploy_ms: Some(30),
            total_ms: Some(60),
        };
        bus.emit(Event::CycleStarted {
            cycle_id: CycleId("cycle-1".to_string()),
            trigger: TriggerKind::Schedule,
        });
        bus.emit(Event::CycleFinished {
            cycle_id: CycleId("cycle-1".to_string()),
            report,
        });
        bus.emit(Event::IntegrationFinished {
            integration: "fake".to_string(),
            outcome: nod_domain::control::IntegrationRunOutcome::Failed,
            detail: Some("failed".to_string()),
            revision: None,
            plan_hash: None,
        });
        bus.emit(Event::IntegrationFinished {
            integration: "fake".to_string(),
            outcome: nod_domain::control::IntegrationRunOutcome::Applied,
            detail: None,
            revision: None,
            plan_hash: None,
        });
        bus.emit(Event::GateEvaluated {
            run_id: RunId("run-gate".to_string()),
            gate: "canary".to_string(),
            passed: true,
            detail: Some("healthy".to_string()),
        });
        bus.emit(Event::GateEvaluated {
            run_id: RunId("run-gate".to_string()),
            gate: "canary".to_string(),
            passed: false,
            detail: Some("degraded".to_string()),
        });
        let current = snapshot.read().unwrap();
        let metrics = &current.metrics;
        assert_eq!(metrics.events_emitted, 6);
        assert_eq!(metrics.cycles_started, 1);
        assert_eq!(metrics.cycles_finished, 1);
        assert_eq!(metrics.cycles_failed, 1);
        assert_eq!(metrics.hosts_deployed, 1);
        assert_eq!(metrics.hosts_rolled_back, 1);
        assert_eq!(metrics.hosts_failed, 1);
        assert_eq!(metrics.hosts_unreachable, 1);
        assert_eq!(metrics.integration_runs, 2);
        assert_eq!(metrics.integration_failures, 1);
        assert_eq!(metrics.gate_checks, 2);
        assert_eq!(metrics.gate_failures, 1);
        assert_eq!(metrics.last_cycle_duration_ms, Some(60));
    }

    #[tokio::test]
    async fn event_bus_updates_snapshot_progress_and_last_cycle() {
        let log = Arc::new(TestLog::new());
        let broadcast = Arc::new(TestBroadcast::new(16));
        let snapshot = snapshot();
        let bus = bus_with(log, broadcast, snapshot.clone());
        let cycle_id = CycleId("cycle-1".to_string());
        let run_id = RunId("cycle-1".to_string());
        bus.emit(Event::CycleStarted {
            cycle_id: cycle_id.clone(),
            trigger: TriggerKind::Gate,
        });
        bus.emit(Event::DeploymentStarted {
            run_id: run_id.clone(),
            action: nod_domain::plan::DeploymentAction::Switch,
            dry_run: false,
            hosts: vec!["atlas".to_string(), "boreas".to_string()],
        });
        bus.emit(Event::HostStateChanged {
            run_id: run_id.clone(),
            host: "atlas".to_string(),
            state: DeploymentState::Switching,
        });
        bus.emit(Event::DeploymentFinished {
            run_id,
            aborted: false,
            outcomes: vec![HostOutcomeDto {
                host: "atlas".to_string(),
                state: DeploymentState::Completed,
                ok: true,
                rolled_back: false,
                failure: None,
                health_verified: Some(true),
                health_verdict: None,
                duration_ms: Some(120),
            }],
            duration_ms: Some(120),
        });
        let report = SyncReport {
            revision: "abc".to_string(),
            previous_revision: None,
            applied: true,
            verified: true,
            hosts: vec![SyncHostReport::new("atlas", SyncHostResult::Deployed)],
            refused: None,
            error: None,
            backoff_secs: 0,
            plan: Vec::new(),
            plan_hash: None,
            gitops_plan: None,
            integrations: Default::default(),
            fetch_ms: Some(10),
            evaluate_ms: Some(20),
            deploy_ms: Some(30),
            total_ms: Some(60),
        };
        bus.emit(Event::CycleFinished {
            cycle_id: cycle_id.clone(),
            report: report.clone(),
        });
        bus.emit(Event::GateHeadChanged {
            previous: None,
            head: "def".to_string(),
        });

        let current = snapshot.read().unwrap();
        match &current.activity {
            Activity::Sweep {
                cycle_id: active_cycle,
                trigger,
                hosts,
                ..
            } => {
                assert_eq!(active_cycle.as_ref(), Some(&cycle_id));
                assert_eq!(*trigger, TriggerKind::Gate);
                assert_eq!(hosts.len(), 2);
                assert_eq!(hosts[0].host, "atlas");
                assert_eq!(hosts[0].state, DeploymentState::Completed);
                assert_eq!(hosts[1].host, "boreas");
                assert_eq!(hosts[1].state, DeploymentState::Prepared);
            }
            other => panic!("unexpected activity: {other:?}"),
        }
        let last_cycle: &CycleSnapshot = current.last_cycle.as_ref().unwrap();
        assert_eq!(last_cycle.cycle_id, cycle_id);
        assert_eq!(last_cycle.trigger, TriggerKind::Gate);
        assert_eq!(last_cycle.report, report);
        assert_eq!(current.last_gate.as_ref().unwrap().head, "def");
    }
}
