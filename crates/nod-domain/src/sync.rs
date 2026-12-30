//! GitOps reconciliation state and reports (ADR-028).
//!
//! Two kinds of data live here, and the distinction matters:
//!
//! * [`SyncState`] is the reconciler's *memory* — what it last attempted and
//!   whether it is backing off. It is never consulted to decide whether a host
//!   is current; closures answer that question.
//! * [`SyncReport`] is the *outcome* of one cycle, expressed in domain terms so
//!   presentation never has to know how the deployment pipeline reports.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::HostAvailability;
use crate::health::HealthVerdict;
use crate::host::HostEntity;
use crate::time::Timestamp;
use crate::watch::SyncOptions;

/// Version of the on-disk state document.
///
/// Version 2 replaced the flat `unreachable` list with per-host memory. The
/// state is memory, never the source of truth: an older document is discarded
/// and costs one sweep, not correctness.
pub const STATE_VERSION: u32 = 3;

/// Maximum verified revisions retained for `nod sync rollback`.
pub const VERIFIED_HISTORY_LIMIT: usize = 20;

/// How old a stored health verdict may be and still count as evidence for the
/// fleet-wide verified marker.
///
/// A deployment's verdicts are fresh by construction; a startup self-check
/// only aggregates verdicts from the recent cycle. A verdict from hours ago is
/// not evidence that the host is healthy now.
pub const HEALTH_FRESHNESS_SECS: u64 = 1800;

/// How often a stored verdict is refreshed, so the fleet-wide marker stays
/// provable between rollouts.
///
/// Half the freshness window: a verdict is replaced well before it stops
/// counting, so one missed pass does not cost the marker.
pub const HEALTH_REFRESH_SECS: u64 = HEALTH_FRESHNESS_SECS / 2;

/// First backoff step after a failed cycle, in seconds.
const BACKOFF_BASE_SECS: u64 = 30;

/// Upper bound for the exponential backoff, in seconds.
const BACKOFF_MAX_SECS: u64 = 600;

/// Seconds since the Unix epoch, in UTC. Used for state and report timestamps.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The reconciler's memory across cycles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// Schema version of this document.
    pub version: u32,
    /// Repository identity, for operator inspection only.
    pub repo: String,
    /// Branch being reconciled.
    pub branch: String,
    /// Revision whose attempt last started.
    pub last_attempt_rev: Option<String>,
    /// Revision that was last successfully activated.
    pub last_applied_rev: Option<String>,
    /// Revision where the fleet was activated **and** verified under the
    /// availability rule (ADR-090).
    ///
    /// Distinct from `last_applied_rev` on purpose: reaching every host that
    /// answered is a deployment, not a proof. Every `always-on` host must be
    /// reachable with a fresh `Healthy` verdict (offline, missing, misconfigured
    /// or stale blocks regardless of `gone_after_secs`). An `intermittent` host
    /// may be absent (missing memory or offline); a present intermittent host
    /// must be reachable with a fresh `Healthy` verdict, and a misconfigured
    /// intermittent host blocks as an observed defect.
    #[serde(default)]
    pub last_verified_rev: Option<String>,
    /// Unix time the verified revision was recorded, when it was.
    #[serde(default)]
    pub verified_at: Option<u64>,
    /// Bounded verified-revision history, oldest first. The newest entry is
    /// the active verified revision and `last_verified_rev` mirrors it.
    #[serde(default)]
    pub verified_history: Vec<String>,
    /// Unix time the fleet's health was last re-observed between deployments.
    ///
    /// Cheap gate for the refresh pass: without it, an idle cycle would have
    /// to discover the fleet just to learn whether anything is stale.
    #[serde(default)]
    pub last_verification_at: Option<u64>,
    /// Consecutive failed cycles; drives the backoff.
    pub consecutive_failures: u32,
    /// Unix time before which no new cycle starts.
    pub backoff_until: Option<u64>,
    /// Revision whose failure the current backoff belongs to. A backoff is a
    /// statement about one revision, not about the fleet: a newer revision
    /// clears it, because the failure cannot apply to code that did not exist.
    #[serde(default)]
    pub backoff_rev: Option<String>,
    /// Marker written before the first activation and cleared after a report.
    pub in_progress: Option<InProgress>,
    /// Unix time the document was last written. `None` for documents written
    /// before the field existed, which is why it is not part of the version.
    #[serde(default)]
    pub saved_at: Option<u64>,
    /// What the last cycles learned about each host, keyed by host name.
    #[serde(default)]
    pub hosts: BTreeMap<String, HostMemory>,
}

/// A cycle that started activating and has not reported yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InProgress {
    /// Revision being deployed.
    pub rev: String,
    /// Unix time the cycle started.
    pub started_at: u64,
    /// Hosts the cycle intended to activate.
    pub hosts: Vec<String>,
}

/// How a host that is not answering is retried (ADR-028).
///
/// The cadence is data, not a constant in the loop: a fleet with a laptop that
/// sleeps for days stretches it without touching code, and a fleet of servers
/// keeps it short without a fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Delay before the first retry, in seconds.
    pub base_secs: u64,
    /// Ceiling for the retry delay, in seconds.
    pub max_secs: u64,
    /// Seconds offline after which a host is labelled gone in status
    /// (0 disables). It is a label and probe-memory threshold only, never a
    /// verification waiver (ADR-090).
    pub gone_after_secs: u64,
}

impl RetryPolicy {
    /// Derives the policy from the reconciler options.
    pub fn from_options(options: &SyncOptions) -> Self {
        Self {
            base_secs: options.offline_backoff_secs.max(1),
            max_secs: options.offline_backoff_max_secs.max(1),
            gone_after_secs: options.gone_after_secs,
        }
    }

    /// Delay before the next probe after `attempts` consecutive failed probes.
    pub fn delay(&self, attempts: u32) -> u64 {
        let shift = attempts.saturating_sub(1).min(16);
        self.base_secs
            .saturating_mul(1u64 << shift)
            .min(self.max_secs.max(self.base_secs))
    }
}

/// What the reconciler knows about one host between cycles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostCondition {
    /// The host answered when it was last probed.
    Reachable,
    /// The host did not answer: off, rebooting, or cut off.
    Offline {
        /// Unix time the outage was first observed.
        since: u64,
        /// Consecutive failed probes.
        attempts: u32,
        /// Unix time before which the host is not probed again.
        next_probe_at: u64,
    },
    /// The host answers but refuses us: a wrong key or a changed host key.
    ///
    /// This is a configuration defect, not an outage. Skipping it like an
    /// offline host would hide a broken rollout behind a plausible label.
    Misconfigured {
        /// Unix time the condition was first observed.
        since: u64,
        /// Operator-facing reason.
        detail: String,
    },
}

impl HostCondition {
    /// Short label for status output and audit records.
    pub fn label(&self) -> &'static str {
        match self {
            HostCondition::Reachable => "reachable",
            HostCondition::Offline { .. } => "offline",
            HostCondition::Misconfigured { .. } => "misconfigured",
        }
    }

    /// Unix time the condition was first observed, when it is a defect.
    pub fn since(&self) -> Option<u64> {
        match self {
            HostCondition::Reachable => None,
            HostCondition::Offline { since, .. } | HostCondition::Misconfigured { since, .. } => {
                Some(*since)
            }
        }
    }

    /// `true` when the host has been away long enough to be labelled gone in
    /// status. Verification does not waive a gone host (ADR-090).
    pub fn is_gone(&self, now: u64, threshold_secs: u64) -> bool {
        if threshold_secs == 0 {
            return false;
        }
        match self {
            HostCondition::Offline { since, .. } => now.saturating_sub(*since) >= threshold_secs,
            _ => false,
        }
    }
}

/// One host's remembered condition and when it was last seen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMemory {
    /// What the last probe learned.
    pub condition: HostCondition,
    /// Unix time the host was last observed answering, zero when never.
    pub last_seen: u64,
    /// What the last deployment concluded about this host's health.
    ///
    /// Persisted so `nod status` can name a degraded host without re-probing,
    /// and so an unreachable host cannot silently keep a stale "healthy".
    #[serde(default)]
    pub health: Option<crate::health::HealthVerdict>,
    /// Unix time the verdict was recorded, when it was.
    #[serde(default)]
    pub health_at: Option<u64>,
}

impl HostMemory {
    /// Whether the stored verdict is missing or old enough to be re-observed.
    ///
    /// A verdict without a timestamp counts as stale: the transition from an
    /// older state document must not be mistaken for a fresh observation.
    pub fn health_is_stale(&self, now: u64) -> bool {
        match self.health_at {
            Some(at) => now.saturating_sub(at) >= HEALTH_REFRESH_SECS,
            None => true,
        }
    }
}

/// The hosts a sweep may probe now, and why the rest wait.
///
/// Kept as a value object so the decision is pure and testable, and so a
/// caller that genuinely wants a full sweep (`nod sync status --drift`) says
/// so explicitly instead of inheriting the daemon's memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbePolicy {
    deferred: BTreeMap<String, String>,
}

impl ProbePolicy {
    /// Probes every host: the caller asked for observation, not for memory.
    pub fn probe_all() -> Self {
        Self::default()
    }

    /// Defers `host` with a reason.
    pub fn defer(&mut self, host: impl Into<String>, reason: impl Into<String>) {
        self.deferred.insert(host.into(), reason.into());
    }

    /// The reason `host` is not probed, when it is deferred.
    pub fn reason(&self, host: &str) -> Option<&str> {
        self.deferred.get(host).map(String::as_str)
    }

    /// `true` when every host may be probed.
    pub fn is_empty(&self) -> bool {
        self.deferred.is_empty()
    }
}

/// A reachable host supports verification only with a fresh `Healthy` verdict.
fn fresh_healthy(memory: &HostMemory, now: u64) -> bool {
    matches!(memory.health, Some(HealthVerdict::Healthy))
        && memory
            .health_at
            .is_some_and(|at| now.saturating_sub(at) <= HEALTH_FRESHNESS_SECS)
}

impl SyncState {
    /// A fresh state document for one repository and branch.
    pub fn new(repo: impl Into<String>, branch: impl Into<String>) -> Self {
        Self {
            version: STATE_VERSION,
            repo: repo.into(),
            branch: branch.into(),
            last_attempt_rev: None,
            last_applied_rev: None,
            last_verified_rev: None,
            verified_at: None,
            verified_history: Vec::new(),
            last_verification_at: None,
            consecutive_failures: 0,
            backoff_until: None,
            backoff_rev: None,
            in_progress: None,
            saved_at: None,
            hosts: BTreeMap::new(),
        }
    }

    /// What is known about `host`, when anything is.
    pub fn host(&self, host: &str) -> Option<&HostMemory> {
        self.hosts.get(host)
    }

    /// The probe policy implied by what the last cycles learned.
    pub fn probe_policy(&self, now: u64, policy: &RetryPolicy) -> ProbePolicy {
        let mut deferred = BTreeMap::new();
        for (name, memory) in &self.hosts {
            if let HostCondition::Offline {
                since,
                attempts,
                next_probe_at,
            } = memory.condition
            {
                if next_probe_at > now {
                    let wait = (next_probe_at - now).min(policy.max_secs.max(1));
                    deferred.insert(
                        name.clone(),
                        format!(
                            "offline since {since} ({attempts} probe(s) failed), next probe in {wait}s"
                        ),
                    );
                }
            }
        }
        ProbePolicy { deferred }
    }

    /// Records that `host` answered.
    pub fn observe_reachable(&mut self, host: &str, now: u64) {
        self.hosts.insert(
            host.to_string(),
            HostMemory {
                condition: HostCondition::Reachable,
                last_seen: now,
                health: self
                    .hosts
                    .get(host)
                    .and_then(|memory| memory.health.clone()),
                health_at: self.hosts.get(host).and_then(|memory| memory.health_at),
            },
        );
    }

    /// Records a failed probe and returns the delay before the next one.
    ///
    /// The `since` of an ongoing outage is preserved, so the report says how
    /// long a host has been away rather than when it was last tried.
    pub fn observe_offline(&mut self, host: &str, now: u64, policy: &RetryPolicy) -> u64 {
        let (since, attempts) = match self.hosts.get(host).map(|m| &m.condition) {
            Some(HostCondition::Offline {
                since, attempts, ..
            }) => (*since, attempts.saturating_add(1)),
            _ => (now, 1),
        };
        let delay = policy.delay(attempts);
        self.hosts.insert(
            host.to_string(),
            HostMemory {
                condition: HostCondition::Offline {
                    since,
                    attempts,
                    next_probe_at: now.saturating_add(delay),
                },
                last_seen: self
                    .hosts
                    .get(host)
                    .map(|memory| memory.last_seen)
                    .unwrap_or(0),
                // An unreachable host has no current health, whatever it had
                // before: its last verdict is not evidence about this cycle.
                health: None,
                health_at: None,
            },
        );
        delay
    }

    /// Records that `host` answers but refuses us: a wrong key or a changed
    /// host key. This is not an outage and must reach the operator.
    pub fn observe_misconfigured(&mut self, host: &str, now: u64, detail: impl Into<String>) {
        let since = match self.hosts.get(host).map(|m| &m.condition) {
            Some(HostCondition::Misconfigured { since, .. }) => *since,
            _ => now,
        };
        self.hosts.insert(
            host.to_string(),
            HostMemory {
                condition: HostCondition::Misconfigured {
                    since,
                    detail: detail.into(),
                },
                last_seen: now,
                health: None,
                health_at: None,
            },
        );
    }

    /// Records the health verdict a deployment reached for `host`.
    ///
    /// A host the sweep has not seen yet is inserted as reachable: the
    /// deployment just talked to it, so that is the condition the memory
    /// should carry.
    pub fn record_health(&mut self, host: &str, verdict: crate::health::HealthVerdict, now: u64) {
        let memory = self.hosts.entry(host.to_string()).or_insert(HostMemory {
            condition: HostCondition::Reachable,
            last_seen: now,
            health: None,
            health_at: None,
        });
        memory.health = Some(verdict);
        memory.health_at = Some(now);
        memory.last_seen = now;
    }

    /// Whether the fleet-wide health refresh pass is due.
    ///
    /// A pass is cheap to skip: the state remembers when the last one ran, so
    /// an idle cycle does not pay for host discovery just to learn that every
    /// verdict is still fresh.
    pub fn verification_is_due(&self, now: u64) -> bool {
        self.last_verification_at
            .is_none_or(|at| now.saturating_sub(at) >= HEALTH_REFRESH_SECS)
    }

    /// Marks `revision` verified when the availability-aware fleet predicate
    /// holds (ADR-090): excuse absence, never excuse an observed defect.
    ///
    /// Returns whether the marker was set. The caller passes the revision it
    /// just proved: an idle cycle can establish "every host runs this head"
    /// by drift, and the marker belongs to that head, not to an older
    /// `last_applied_rev` that has not caught up yet.
    ///
    /// * `always-on`: must be reachable with a fresh `Healthy` verdict.
    ///   Offline (even past `gone_after_secs`), missing memory, misconfigured
    ///   or stale/unhealthy all block.
    /// * `intermittent`: missing memory or offline is absence/pending and
    ///   non-blocking; misconfigured blocks as an observed defect; a
    ///   reachable host must have a fresh `Healthy` verdict.
    ///
    /// A missing baseline never counts. Verification is a complete
    /// observation of the fleet, not an assumption about the hosts nobody
    /// looked at.
    pub fn mark_verified_when_all_healthy(
        &mut self,
        revision: &str,
        hosts: &[HostEntity],
        now: u64,
    ) -> bool {
        if !self.verified_fleet_healthy(hosts, now) {
            return false;
        }
        self.record_verified_revision(revision, now);
        true
    }

    /// Seeds the verified history from the scalar marker on upgrade and trims
    /// it to the configured bound.
    pub fn normalize_verified_history(&mut self) {
        if self.verified_history.is_empty() {
            if let Some(revision) = self.last_verified_rev.as_ref() {
                if !revision.is_empty() {
                    self.verified_history.push(revision.clone());
                }
            }
        } else if self.last_verified_rev.is_none() {
            self.last_verified_rev = self.verified_history.last().cloned();
        } else if self.verified_history.last() != self.last_verified_rev.as_ref() {
            if let Some(revision) = self.last_verified_rev.clone() {
                self.verified_history.push(revision);
            }
        }
        if self.verified_history.len() > VERIFIED_HISTORY_LIMIT {
            let excess = self.verified_history.len() - VERIFIED_HISTORY_LIMIT;
            self.verified_history.drain(0..excess);
        }
    }

    /// The previous verified revision, or `None` when fewer than two distinct
    /// verified revisions are recorded.
    pub fn previous_verified_revision(&self) -> Option<&str> {
        let active = self.verified_history.last()?;
        self.verified_history
            .iter()
            .rev()
            .skip(1)
            .find(|revision| *revision != active)
            .map(String::as_str)
            .or_else(|| {
                // Support callers that constructed state before normalization.
                self.last_verified_rev
                    .as_deref()
                    .filter(|revision| !revision.is_empty() && *revision != active.as_str())
            })
    }

    /// Records `revision` as verified.
    ///
    /// The same revision updates the newest entry; a different revision
    /// pushes a new entry. The newest entry mirrors `last_verified_rev`.
    fn record_verified_revision(&mut self, revision: &str, now: u64) {
        if revision.is_empty() {
            return;
        }
        if self.verified_history.last().map(String::as_str) != Some(revision) {
            self.verified_history.push(revision.to_string());
            if self.verified_history.len() > VERIFIED_HISTORY_LIMIT {
                let excess = self.verified_history.len() - VERIFIED_HISTORY_LIMIT;
                self.verified_history.drain(0..excess);
            }
        }
        self.last_verified_rev = Some(revision.to_string());
        self.verified_at = Some(now);
    }

    /// Whether the selected fleet satisfies the availability-aware
    /// verification predicate (ADR-090).
    fn verified_fleet_healthy(&self, hosts: &[HostEntity], now: u64) -> bool {
        if self.last_applied_rev.is_none() || hosts.is_empty() {
            return false;
        }
        hosts.iter().all(|host| {
            let memory = self.hosts.get(&host.name);
            match host.availability() {
                HostAvailability::AlwaysOn => memory.is_some_and(|memory| {
                    matches!(memory.condition, HostCondition::Reachable)
                        && fresh_healthy(memory, now)
                }),
                HostAvailability::Intermittent => match memory {
                    None => true,
                    Some(memory) => match &memory.condition {
                        HostCondition::Offline { .. } => true,
                        HostCondition::Misconfigured { .. } => false,
                        HostCondition::Reachable => fresh_healthy(memory, now),
                    },
                },
            }
        })
    }

    /// Verifies a rollback target and pops newer verified revisions on success.
    ///
    /// The history only changes under the same availability-aware fleet
    /// predicate as [`Self::mark_verified_when_all_healthy`] (ADR-090).
    pub fn complete_rollback_when_all_healthy(
        &mut self,
        target: &str,
        hosts: &[HostEntity],
        now: u64,
    ) -> bool {
        if !self.verified_fleet_healthy(hosts, now) {
            return false;
        }
        if !self
            .verified_history
            .iter()
            .any(|revision| revision == target)
        {
            return false;
        }
        let Some(position) = self
            .verified_history
            .iter()
            .rposition(|revision| revision == target)
        else {
            return false;
        };
        self.verified_history.truncate(position + 1);
        self.last_verified_rev = Some(target.to_string());
        self.last_applied_rev = Some(target.to_string());
        self.verified_at = Some(now);
        self.consecutive_failures = 0;
        self.backoff_until = None;
        self.backoff_rev = None;
        self.in_progress = None;
        true
    }

    /// Seconds still to wait before the next cycle, zero when not backing off.
    ///
    /// Capped at the backoff ceiling: a wall clock that jumped backwards must
    /// not turn a 10-minute pause into an hour-long one.
    pub fn backoff_remaining(&self, now: u64) -> u64 {
        self.backoff_until
            .map(|until| until.saturating_sub(now))
            .unwrap_or(0)
            .min(BACKOFF_MAX_SECS)
    }

    /// Records a failed cycle for `rev` and returns the backoff that applies.
    pub fn record_failure(&mut self, now: u64, rev: impl Into<String>) -> u64 {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let shift = self.consecutive_failures.saturating_sub(1).min(6);
        let backoff = BACKOFF_BASE_SECS
            .saturating_mul(1u64 << shift)
            .min(BACKOFF_MAX_SECS);
        self.backoff_until = Some(now.saturating_add(backoff));
        self.backoff_rev = Some(rev.into());
        self.in_progress = None;
        backoff
    }

    /// Drops a backoff that belonged to a superseded revision.
    ///
    /// Returns `true` when a backoff was cleared. The caller observed a remote
    /// head that is not the revision that failed, so waiting out the backoff
    /// would only delay the fix.
    pub fn supersede_backoff(&mut self, remote: &str) -> bool {
        if self.backoff_remaining(now_secs()) == 0 {
            return false;
        }
        if self.backoff_rev.as_deref() == Some(remote) {
            return false;
        }
        self.consecutive_failures = 0;
        self.backoff_until = None;
        self.backoff_rev = None;
        true
    }

    /// Records a successful cycle: the backoff resets and the revision is
    /// remembered as applied and verified.
    pub fn record_success(&mut self, rev: impl Into<String>) {
        let rev = rev.into();
        self.last_applied_rev = Some(rev.clone());
        self.record_verified_revision(&rev, now_secs());
        self.consecutive_failures = 0;
        self.backoff_until = None;
        self.backoff_rev = None;
        self.in_progress = None;
    }

    /// Records a cycle whose selected fleet is settled (every answered host
    /// succeeded and no host failed; absent intermittent hosts are pending),
    /// without claiming verification: a host may still be unobserved or owe a
    /// reboot. Always-on unreachable/misconfigured fleets are not settled and
    /// must not call this.
    pub fn record_deployed(&mut self, rev: impl Into<String>) {
        self.last_applied_rev = Some(rev.into());
        self.consecutive_failures = 0;
        self.backoff_until = None;
        self.backoff_rev = None;
        self.in_progress = None;
    }

    /// Marks the start of an activation phase.
    pub fn begin_progress(&mut self, rev: impl Into<String>, hosts: Vec<String>, now: u64) {
        let rev = rev.into();
        self.last_attempt_rev = Some(rev.clone());
        self.in_progress = Some(InProgress {
            rev,
            started_at: now,
            hosts,
        });
    }
}

/// What happened to one host in a cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncHostResult {
    /// Activated successfully.
    Deployed,
    /// Closure already matched; nothing was activated.
    Unchanged,
    /// Activation failed and the host returned to its previous generation.
    RolledBack,
    /// Activation failed and the host stayed failed.
    Failed,
    /// The host did not answer; retried next cycle. Pending/absent when the
    /// host profile declares `intermittent`.
    Unreachable,
    /// Selected but not attempted (dry run, or the cycle aborted).
    Skipped,
}

impl SyncHostResult {
    /// `true` when the host needs no further action.
    pub fn is_settled(self) -> bool {
        match self {
            SyncHostResult::Deployed | SyncHostResult::Unchanged => true,
            SyncHostResult::RolledBack
            | SyncHostResult::Failed
            | SyncHostResult::Unreachable
            | SyncHostResult::Skipped => false,
        }
    }

    /// `true` when the host failed in a way that needs operator attention.
    ///
    /// An unreachable host is not a failure: it is skipped and retried, and a
    /// cycle that only saw unreachable hosts must not back off or claim the
    /// fleet is current.
    pub fn is_failure(self) -> bool {
        matches!(self, SyncHostResult::Failed | SyncHostResult::RolledBack)
    }
}

/// One host's result within a cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncHostReport {
    /// Host name.
    pub host: String,
    /// Outcome.
    pub result: SyncHostResult,
    /// Failure detail, when the outcome is not settled.
    pub detail: Option<String>,
    /// What health verification concluded, when it ran (ADR-029).
    #[serde(default)]
    pub health: Option<crate::health::HealthVerdict>,
    /// Wall-clock duration for this host in milliseconds, when measured.
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

impl SyncHostReport {
    /// Builds a settled or failed host report.
    pub fn new(host: impl Into<String>, result: SyncHostResult) -> Self {
        Self {
            host: host.into(),
            result,
            detail: None,
            health: None,
            duration_ms: None,
        }
    }

    /// Attaches the health verdict the deployment reached.
    pub fn with_health(mut self, health: Option<crate::health::HealthVerdict>) -> Self {
        self.health = health;
        self
    }

    /// Attaches failure detail.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Attaches the measured per-host duration.
    pub fn with_duration_ms(mut self, duration_ms: Option<u64>) -> Self {
        self.duration_ms = duration_ms;
        self
    }
}

/// The outcome of one reconciliation cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncReport {
    /// Revision the cycle ended at (the local head after integration).
    pub revision: String,
    /// Revision the cycle started at, when known.
    pub previous_revision: Option<String>,
    /// `true` only when the selected fleet is settled under the availability
    /// rule: every answered host succeeded and no host failed. An absent
    /// `intermittent` host is pending and does not make this false; an
    /// unreachable or misconfigured `always-on` host and a misconfigured
    /// intermittent host do.
    pub applied: bool,
    /// `true` only when the availability-aware verification predicate holds
    /// (ADR-090): always-on hosts and present intermittent hosts fresh and
    /// healthy, absent intermittent hosts excused. A deployment that merely
    /// ran is not a verification.
    #[serde(default)]
    pub verified: bool,
    /// Per-host outcomes.
    pub hosts: Vec<SyncHostReport>,
    /// Why the cycle refused to act, when it did.
    pub refused: Option<String>,
    /// Why the cycle failed, when it did.
    pub error: Option<String>,
    /// Seconds the reconciler will wait before the next attempt.
    pub backoff_secs: u64,
    /// What a plan would do per host; only populated for dry-run and plan mode.
    #[serde(default)]
    pub plan: Vec<SyncPlanEntry>,
    /// Deterministic digest of the dry-run/apply plan, when computed.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Full deterministic GitOps plan (source, targets, groups, distribution,
    /// waves, authority), when computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gitops_plan: Option<Box<crate::gitops::GitOpsPlan>>,
    /// Rollout-coupled integration node states for this cycle, when any.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub integrations: BTreeMap<String, crate::rollout::GitOpsIntegrationRollout>,
    /// Time spent checking/fetching/integrating the revision, when measured.
    #[serde(default)]
    pub fetch_ms: Option<u64>,
    /// Time spent probing and evaluating hosts, when measured.
    #[serde(default)]
    pub evaluate_ms: Option<u64>,
    /// Time spent deploying changed hosts, when measured.
    #[serde(default)]
    pub deploy_ms: Option<u64>,
    /// Total cycle duration in milliseconds, when measured.
    #[serde(default)]
    pub total_ms: Option<u64>,
}

/// One host's entry in a deployment plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncPlanEntry {
    /// Host name.
    pub host: String,
    /// Closure the host runs now, when known.
    pub current: Option<PathBuf>,
    /// Closure the host would run.
    pub target: PathBuf,
    /// Units the activation would start, restart or stop, when the closure is
    /// available locally (`switch-to-configuration dry-activate`).
    #[serde(default)]
    pub units: Option<String>,
}

/// One host's line in a status report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncHostStatus {
    /// Host name.
    pub host: String,
    /// Declared fleet availability (`always-on` default for older payloads).
    #[serde(default)]
    pub availability: HostAvailability,
    /// `true` when the host is absent/pending: intermittent and unreachable.
    /// Absence is excused for verification; `false` with `unreachable` means
    /// blocking or an observed defect.
    #[serde(default)]
    pub pending: bool,
    /// Whether the declared closure differs from the live one.
    pub drifted: bool,
    /// Whether the host did not answer.
    pub unreachable: bool,
    /// Live closure, when known.
    pub current: Option<String>,
    /// Declared closure, when the host answered.
    pub target: Option<String>,
    /// Why the declared closure could not be evaluated, when it could not.
    #[serde(default)]
    pub error: Option<String>,
    /// Why the host did not answer or could not be inspected, when it could
    /// not (`error` remains the declared-closure failure).
    #[serde(default)]
    pub detail: Option<String>,
    /// What the last deployment concluded about this host's health.
    #[serde(default)]
    pub health: Option<crate::health::HealthVerdict>,
    /// When that verdict was recorded.
    #[serde(default)]
    pub health_at: Option<Timestamp>,
}

/// One host's remembered condition, for status output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostStateEntry {
    /// Host name.
    pub host: String,
    /// Declared availability when the current host profile is known.
    #[serde(default)]
    pub availability: Option<HostAvailability>,
    /// `true` when the condition is excused absence: intermittent and
    /// offline. `false` on a non-reachable condition means blocking (an
    /// always-on outage or a misconfigured host).
    #[serde(default)]
    pub pending: bool,
    /// Condition label: `reachable`, `offline`, `misconfigured` or `gone`.
    pub label: String,
    /// When the condition was first observed, when it is a defect.
    pub since: Option<Timestamp>,
    /// Seconds until the next probe, when the host is deferred.
    pub next_probe_in: Option<u64>,
    /// Operator-facing detail, when the condition carries one.
    #[serde(default)]
    pub detail: Option<String>,
}

/// Snapshot of the reconciler's view: revisions, state and optional drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncStatus {
    /// Commit checked out in the reconciler's repository.
    pub local_revision: String,
    /// Commit the remote branch points at, when reachable.
    pub remote_revision: Option<String>,
    /// Revision the last settled cycle recorded.
    pub applied_revision: Option<String>,
    /// Revision verified under the availability-aware fleet predicate
    /// (ADR-090). `None` says no cycle has proven the fleet yet.
    #[serde(default)]
    pub verified_revision: Option<String>,
    /// When the verified revision was recorded.
    #[serde(default)]
    pub verified_at: Option<Timestamp>,
    /// Bounded verified revision history, oldest first (rollback targets).
    #[serde(default)]
    pub verified_history: Vec<String>,
    /// Whether the applied revision differs from the remote one; `None` when
    /// the remote could not be read.
    pub behind: Option<bool>,
    /// Seconds until the next attempt, when backing off.
    pub backoff_secs: u64,
    /// When the reconciler last wrote this state; `None` when it cannot say.
    /// A verdict without an age is a claim without a date, and a claim without
    /// a date is what made "offline" ambiguous.
    #[serde(default)]
    pub observed_at: Option<Timestamp>,
    /// What the state remembers about each host.
    #[serde(default)]
    pub conditions: Vec<HostStateEntry>,
    /// Per-host drift, populated on request.
    #[serde(default)]
    pub hosts: Vec<SyncHostStatus>,
    /// Why the state document could not be read, when it could not.
    #[serde(default)]
    pub state_error: Option<String>,
    /// Persisted GitOps rollout state, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<crate::rollout::GitOpsRolloutState>,
    /// Why the rollout state document could not be read, when it could not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_error: Option<String>,
    /// Local target-side pull permit status, when configured/bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull: Option<crate::permit::PullPermitStatus>,
}

impl SyncReport {
    /// A cycle that did nothing because it was refused before acting.
    pub fn refused(revision: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            revision: revision.into(),
            previous_revision: None,
            applied: false,
            verified: false,
            hosts: Vec::new(),
            refused: Some(reason.into()),
            error: None,
            backoff_secs: 0,
            plan: Vec::new(),
            plan_hash: None,
            gitops_plan: None,
            integrations: BTreeMap::new(),
            fetch_ms: None,
            evaluate_ms: None,
            deploy_ms: None,
            total_ms: None,
        }
    }

    /// A cycle that failed after it started acting.
    pub fn failed(revision: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            revision: revision.into(),
            previous_revision: None,
            applied: false,
            verified: false,
            hosts: Vec::new(),
            refused: None,
            error: Some(error.into()),
            backoff_secs: 0,
            plan: Vec::new(),
            plan_hash: None,
            gitops_plan: None,
            integrations: BTreeMap::new(),
            fetch_ms: None,
            evaluate_ms: None,
            deploy_ms: None,
            total_ms: None,
        }
    }

    /// `true` when the cycle neither refused nor failed.
    pub fn is_success(&self) -> bool {
        self.refused.is_none() && self.error.is_none() && self.applied
    }

    /// Hosts that were actually activated.
    pub fn deployed(&self) -> Vec<&SyncHostReport> {
        self.hosts
            .iter()
            .filter(|h| h.result == SyncHostResult::Deployed)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verdict_without_a_timestamp_is_stale() {
        let memory = HostMemory {
            condition: HostCondition::Reachable,
            last_seen: 10,
            health: Some(HealthVerdict::Healthy),
            health_at: None,
        };

        assert!(memory.health_is_stale(10));
    }

    #[test]
    fn a_verdict_is_stale_after_half_the_freshness_window() {
        let memory = HostMemory {
            condition: HostCondition::Reachable,
            last_seen: 0,
            health: Some(HealthVerdict::Healthy),
            health_at: Some(100),
        };

        assert!(!memory.health_is_stale(100 + HEALTH_REFRESH_SECS - 1));
        assert!(memory.health_is_stale(100 + HEALTH_REFRESH_SECS));
    }

    #[test]
    fn an_empty_fleet_is_never_verified() {
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());

        assert!(!state.mark_verified_when_all_healthy("abc", &[], 1));
        assert_eq!(state.last_verified_rev, None);
    }

    fn host(name: &str) -> HostEntity {
        HostEntity::new(name, "10.0.0.1", false)
    }

    fn intermittent_host(name: &str) -> HostEntity {
        let mut host = host(name);
        host.nod_config.availability = HostAvailability::Intermittent;
        host
    }

    #[test]
    fn an_always_on_host_offline_past_gone_still_blocks_the_marker() {
        let now = 200_000;
        let hosts = vec![host("a"), host("b")];
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());
        state.observe_reachable("a", now);
        state.record_health("a", HealthVerdict::Healthy, now);

        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("b", 1, &policy);

        assert!(
            !state.mark_verified_when_all_healthy("abc", &hosts, now),
            "gone_after_secs no longer waives verification"
        );
    }

    #[test]
    fn an_always_on_host_missing_memory_blocks_the_marker() {
        let now = 200_000;
        let hosts = vec![host("a")];
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());
        assert!(!state.mark_verified_when_all_healthy("abc", &hosts, now));
    }

    #[test]
    fn an_always_on_host_offline_blocks_the_marker() {
        let now = 200_000;
        let hosts = vec![host("a"), host("b")];
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());
        state.observe_reachable("a", now);
        state.record_health("a", HealthVerdict::Healthy, now);

        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("b", now - 1_000, &policy);

        assert!(!state.mark_verified_when_all_healthy("abc", &hosts, now));
    }

    #[test]
    fn an_always_on_misconfigured_host_blocks_the_marker() {
        let now = 200_000;
        let hosts = vec![host("a"), host("b")];
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());
        state.observe_reachable("a", now);
        state.record_health("a", HealthVerdict::Healthy, now);
        state.observe_misconfigured("b", now - 10, "bad key");

        assert!(!state.mark_verified_when_all_healthy("abc", &hosts, now));
    }

    #[test]
    fn intermittent_absence_is_pending_and_does_not_block() {
        let now = 200_000;
        let hosts = vec![host("server"), intermittent_host("laptop")];
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);

        // Missing memory is absence.
        assert!(state.mark_verified_when_all_healthy("abc", &hosts, now));

        // Offline is absence regardless of duration.
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("laptop", 1, &policy);
        assert!(state.mark_verified_when_all_healthy("abc", &hosts, now));
    }

    #[test]
    fn intermittent_observed_defects_and_unhealthy_present_hosts_block() {
        let now = 200_000;
        let hosts = vec![host("server"), intermittent_host("laptop")];

        // Misconfigured is an observed defect.
        let mut misconfigured = SyncState::new("repo", "main");
        misconfigured.last_applied_rev = Some("abc".to_string());
        misconfigured.observe_reachable("server", now);
        misconfigured.record_health("server", HealthVerdict::Healthy, now);
        misconfigured.observe_misconfigured("laptop", now - 10, "bad key");
        assert!(!misconfigured.mark_verified_when_all_healthy("abc", &hosts, now));

        // Reachable without a verdict blocks.
        let mut missing_health = SyncState::new("repo", "main");
        missing_health.last_applied_rev = Some("abc".to_string());
        missing_health.observe_reachable("server", now);
        missing_health.record_health("server", HealthVerdict::Healthy, now);
        missing_health.observe_reachable("laptop", now);
        assert!(
            !missing_health.mark_verified_when_all_healthy("abc", &hosts, now),
            "a present host without an observation is not excused absence"
        );

        // Reachable unhealthy blocks.
        let mut unhealthy = SyncState::new("repo", "main");
        unhealthy.last_applied_rev = Some("abc".to_string());
        unhealthy.observe_reachable("server", now);
        unhealthy.record_health("server", HealthVerdict::Healthy, now);
        unhealthy.observe_reachable("laptop", now);
        unhealthy.record_health(
            "laptop",
            HealthVerdict::Degraded {
                problems: vec!["web.service".into()],
            },
            now,
        );
        assert!(!unhealthy.mark_verified_when_all_healthy("abc", &hosts, now));

        // Reachable stale healthy blocks.
        let mut stale = SyncState::new("repo", "main");
        stale.last_applied_rev = Some("abc".to_string());
        stale.observe_reachable("server", now);
        stale.record_health("server", HealthVerdict::Healthy, now);
        stale.observe_reachable("laptop", now);
        stale.record_health(
            "laptop",
            HealthVerdict::Healthy,
            now - HEALTH_FRESHNESS_SECS - 1,
        );
        assert!(!stale.mark_verified_when_all_healthy("abc", &hosts, now));
    }

    #[test]
    fn intermittent_reachable_fresh_healthy_allows_the_marker() {
        let now = 200_000;
        let hosts = vec![host("server"), intermittent_host("laptop")];
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());
        for name in ["server", "laptop"] {
            state.observe_reachable(name, now);
            state.record_health(name, HealthVerdict::Healthy, now);
        }
        assert!(state.mark_verified_when_all_healthy("abc", &hosts, now));
    }

    #[test]
    fn mixed_fleet_requires_always_on_and_observed_intermittent_hosts() {
        let now = 200_000;
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        let hosts = vec![
            host("server"),
            intermittent_host("laptop"),
            intermittent_host("desktop"),
        ];
        let mut state = SyncState::new("repo", "main");
        state.last_applied_rev = Some("abc".to_string());
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        state.observe_offline("laptop", 1, &policy);
        state.observe_reachable("desktop", now);
        state.record_health("desktop", HealthVerdict::Healthy, now);
        assert!(state.mark_verified_when_all_healthy("abc", &hosts, now));

        let mut always_on_offline = state.clone();
        always_on_offline.observe_offline("server", 1, &policy);
        assert!(!always_on_offline.mark_verified_when_all_healthy("abc", &hosts, now));

        let mut present_intermittent_bad = state.clone();
        present_intermittent_bad.observe_reachable("desktop", now);
        present_intermittent_bad.record_health(
            "desktop",
            HealthVerdict::Unverified {
                reason: "probe failed".into(),
            },
            now,
        );
        assert!(!present_intermittent_bad.mark_verified_when_all_healthy("abc", &hosts, now));
    }

    #[test]
    fn rollback_verification_uses_the_same_availability_rule() {
        let now = 200_000;
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        let hosts = vec![host("server"), intermittent_host("laptop")];
        let mut state = SyncState::new("repo", "main");
        state.record_success("v1");
        state.record_success("v2");
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        state.observe_offline("laptop", 1, &policy);
        assert!(state.complete_rollback_when_all_healthy("v1", &hosts, now));

        let mut blocked = SyncState::new("repo", "main");
        blocked.record_success("v1");
        blocked.record_success("v2");
        blocked.observe_offline("server", 1, &policy);
        blocked.observe_reachable("laptop", now);
        blocked.record_health("laptop", HealthVerdict::Healthy, now);
        assert!(!blocked.complete_rollback_when_all_healthy("v1", &hosts, now));

        let mut defect = SyncState::new("repo", "main");
        defect.record_success("v1");
        defect.record_success("v2");
        defect.observe_reachable("server", now);
        defect.record_health("server", HealthVerdict::Healthy, now);
        defect.observe_misconfigured("laptop", now, "bad key");
        assert!(!defect.complete_rollback_when_all_healthy("v1", &hosts, now));
    }

    #[test]
    fn backoff_grows_exponentially_and_is_capped() {
        let mut state = SyncState::new("repo", "main");
        assert_eq!(state.record_failure(100, "a"), 30);
        assert_eq!(state.record_failure(200, "a"), 60);
        assert_eq!(state.record_failure(300, "a"), 120);
        for _ in 0..10 {
            state.record_failure(400, "a");
        }
        assert_eq!(state.backoff_until, Some(400 + BACKOFF_MAX_SECS));
    }

    #[test]
    fn success_clears_backoff_and_records_revision() {
        let mut state = SyncState::new("repo", "main");
        state.record_failure(100, "a");
        state.record_success("abc");
        assert_eq!(state.last_applied_rev.as_deref(), Some("abc"));
        assert_eq!(state.consecutive_failures, 0);
        assert_eq!(state.backoff_until, None);
        assert_eq!(state.backoff_remaining(100), 0);
    }

    #[test]
    fn a_deployment_without_verification_is_not_a_verified_revision() {
        let mut state = SyncState::new("repo", "main");
        state.record_deployed("abc");
        assert_eq!(state.last_applied_rev.as_deref(), Some("abc"));
        assert_eq!(
            state.last_verified_rev, None,
            "reaching every host that answered is not a proof"
        );

        state.record_success("abc");
        assert_eq!(state.last_verified_rev.as_deref(), Some("abc"));
    }

    #[test]
    fn an_offline_host_loses_its_health_verdict() {
        use crate::health::HealthVerdict;

        let mut state = SyncState::new("repo", "main");
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_reachable("atlas", 100);
        state.record_health("atlas", HealthVerdict::Healthy, 100);
        assert!(state.host("atlas").unwrap().health.is_some());

        state.observe_offline("atlas", 200, &policy);
        assert!(
            state.host("atlas").unwrap().health.is_none(),
            "a stale verdict is not evidence about this cycle"
        );
    }

    #[test]
    fn a_state_document_written_before_verified_revisions_still_loads() {
        let json = r#"{"version":2,"repo":"repo","branch":"main","last_attempt_rev":null,"last_applied_rev":"abc","consecutive_failures":0,"backoff_until":null,"in_progress":null,"hosts":{}}"#;
        let state: SyncState = serde_json::from_str(json).unwrap();
        assert_eq!(state.last_applied_rev.as_deref(), Some("abc"));
        assert_eq!(state.last_verified_rev, None);
    }

    #[test]
    fn verified_history_pushes_new_updates_same_and_pops_on_rollback() {
        let mut state = SyncState::new("repo", "main");
        state.record_success("v1");
        state.record_success("v1");
        assert_eq!(state.verified_history, vec!["v1".to_string()]);
        state.record_success("v2");
        assert_eq!(
            state.verified_history,
            vec!["v1".to_string(), "v2".to_string()]
        );
        assert_eq!(state.previous_verified_revision(), Some("v1"));

        let now = 200_000;
        let hosts = vec![host("a")];
        state.last_applied_rev = Some("v1".to_string());
        state.observe_reachable("a", now);
        state.record_health("a", HealthVerdict::Healthy, now);
        assert!(state.complete_rollback_when_all_healthy("v1", &hosts, now));
        assert_eq!(state.verified_history, vec!["v1".to_string()]);
        assert_eq!(state.last_verified_rev.as_deref(), Some("v1"));
        assert_eq!(state.last_applied_rev.as_deref(), Some("v1"));
        assert_eq!(state.previous_verified_revision(), None);
    }

    #[test]
    fn verified_history_is_bounded() {
        let mut state = SyncState::new("repo", "main");
        for index in 0..(VERIFIED_HISTORY_LIMIT + 3) {
            state.record_success(format!("v{index}"));
        }
        assert_eq!(state.verified_history.len(), VERIFIED_HISTORY_LIMIT);
        assert_eq!(state.verified_history.first().unwrap(), "v3");
        assert_eq!(
            state.verified_history.last().unwrap(),
            &format!("v{}", VERIFIED_HISTORY_LIMIT + 2)
        );
    }

    #[test]
    fn old_state_seeds_verified_history_from_last_verified_revision() {
        let json = r#"{"version":2,"repo":"repo","branch":"main","last_attempt_rev":null,"last_applied_rev":"abc","last_verified_rev":"abc","verified_at":5,"consecutive_failures":0,"backoff_until":null,"in_progress":null,"hosts":{}}"#;
        let mut state: SyncState = serde_json::from_str(json).unwrap();
        assert!(state.verified_history.is_empty());
        state.normalize_verified_history();
        assert_eq!(state.verified_history, vec!["abc".to_string()]);
        assert_eq!(state.previous_verified_revision(), None);
    }

    #[test]
    fn backoff_remaining_never_underflows() {
        let mut state = SyncState::new("repo", "main");
        state.record_failure(100, "a");
        assert_eq!(state.backoff_remaining(1000), 0);
    }

    #[test]
    fn progress_marker_records_attempt_and_hosts() {
        let mut state = SyncState::new("repo", "main");
        state.begin_progress("rev1", vec!["a".into()], 42);
        let progress = state.in_progress.as_ref().unwrap();
        assert_eq!(progress.rev, "rev1");
        assert_eq!(progress.started_at, 42);
        assert_eq!(state.last_attempt_rev.as_deref(), Some("rev1"));
    }

    #[test]
    fn report_timings_round_trip_and_default_to_none() {
        let report = SyncReport {
            revision: "abc".to_string(),
            previous_revision: None,
            applied: true,
            verified: true,
            hosts: vec![
                SyncHostReport::new("atlas", SyncHostResult::Deployed).with_duration_ms(Some(12))
            ],
            refused: None,
            error: None,
            backoff_secs: 0,
            plan: Vec::new(),
            plan_hash: None,
            gitops_plan: None,
            integrations: Default::default(),
            fetch_ms: Some(1),
            evaluate_ms: Some(2),
            deploy_ms: Some(3),
            total_ms: Some(6),
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["fetch_ms"], 1);
        assert_eq!(value["evaluate_ms"], 2);
        assert_eq!(value["deploy_ms"], 3);
        assert_eq!(value["total_ms"], 6);
        assert_eq!(value["hosts"][0]["duration_ms"], 12);
        let parsed: SyncReport = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, report);

        let mut legacy = serde_json::to_value(&report).unwrap();
        for key in ["fetch_ms", "evaluate_ms", "deploy_ms", "total_ms"] {
            legacy.as_object_mut().unwrap().remove(key);
        }
        legacy["hosts"][0]
            .as_object_mut()
            .unwrap()
            .remove("duration_ms");
        let parsed: SyncReport = serde_json::from_value(legacy).unwrap();
        assert!(parsed.fetch_ms.is_none());
        assert!(parsed.evaluate_ms.is_none());
        assert!(parsed.deploy_ms.is_none());
        assert!(parsed.total_ms.is_none());
        assert!(parsed.hosts[0].duration_ms.is_none());
    }

    #[test]
    fn legacy_status_payloads_default_availability_and_pending() {
        let host: SyncHostStatus = serde_json::from_str(
            r#"{"host":"atlas","drifted":false,"unreachable":true,"current":null,"target":null}"#,
        )
        .unwrap();
        assert_eq!(host.availability, HostAvailability::AlwaysOn);
        assert!(!host.pending);

        let entry: HostStateEntry = serde_json::from_str(
            r#"{"host":"atlas","label":"offline","since":null,"next_probe_in":null}"#,
        )
        .unwrap();
        assert_eq!(entry.availability, None);
        assert!(!entry.pending);
    }

    #[test]
    fn host_status_detail_roundtrips_and_legacy_payloads_default_to_none() {
        let host = SyncHostStatus {
            host: "atlas".into(),
            availability: HostAvailability::AlwaysOn,
            pending: false,
            drifted: false,
            unreachable: true,
            current: None,
            target: None,
            error: None,
            detail: Some("deferred: offline retry not due".into()),
            health: None,
            health_at: None,
        };
        let value = serde_json::to_value(&host).unwrap();
        assert_eq!(value["detail"], "deferred: offline retry not due");
        let parsed: SyncHostStatus = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, host);

        let legacy: SyncHostStatus = serde_json::from_str(
            r#"{"host":"atlas","drifted":false,"unreachable":true,"current":null,"target":null}"#,
        )
        .unwrap();
        assert!(legacy.detail.is_none());
    }

    #[test]
    fn refused_reports_are_not_success() {
        let report = SyncReport::refused("abc", "dirty worktree");
        assert!(!report.is_success());
        assert!(report.refused.is_some());
        assert!(report.error.is_none());
    }

    fn retry_policy() -> RetryPolicy {
        RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        }
    }

    #[test]
    fn the_retry_delay_grows_and_is_capped() {
        let policy = retry_policy();
        assert_eq!(policy.delay(1), 60);
        assert_eq!(policy.delay(2), 120);
        assert_eq!(policy.delay(3), 240);
        assert_eq!(policy.delay(50), 1800);
    }

    #[test]
    fn a_host_is_deferred_until_its_retry_is_due() {
        let policy = retry_policy();
        let mut state = SyncState::new("repo", "main");
        state.observe_offline("atlas", 1_000, &policy);

        let early = state.probe_policy(1_010, &policy);
        assert!(
            early.reason("atlas").is_some(),
            "probing before the retry is due is the cost this exists to avoid"
        );

        let due = state.probe_policy(1_060, &policy);
        assert!(due.reason("atlas").is_none());
    }

    #[test]
    fn an_outage_keeps_its_original_start_time() {
        let policy = retry_policy();
        let mut state = SyncState::new("repo", "main");
        state.observe_offline("atlas", 1_000, &policy);
        state.observe_offline("atlas", 5_000, &policy);
        assert_eq!(
            state.host("atlas").and_then(|m| m.condition.since()),
            Some(1_000),
            "the report must say when the host went away, not when it was retried"
        );
    }

    #[test]
    fn a_refusal_is_stored_as_a_defect_not_an_outage() {
        let mut state = SyncState::new("repo", "main");
        state.observe_misconfigured("atlas", 1_000, "Permission denied (publickey)");
        let memory = state.host("atlas").unwrap();
        assert_eq!(memory.condition.label(), "misconfigured");
        assert!(!memory.condition.is_gone(200_000, 86_400));
    }

    #[test]
    fn a_host_offline_past_the_threshold_is_gone() {
        let policy = retry_policy();
        let mut state = SyncState::new("repo", "main");
        state.observe_offline("atlas", 1_000, &policy);
        let condition = &state.host("atlas").unwrap().condition;
        assert!(!condition.is_gone(10_000, policy.gone_after_secs));
        assert!(condition.is_gone(90_000, policy.gone_after_secs));
    }

    #[test]
    fn a_newer_revision_clears_the_backoff() {
        let mut state = SyncState::new("repo", "main");
        state.record_failure(now_secs(), "bad");
        assert!(
            state.supersede_backoff("fix"),
            "waiting out a backoff for code that does not exist is pure delay"
        );
        assert_eq!(state.backoff_remaining(now_secs()), 0);
        assert_eq!(state.consecutive_failures, 0);
    }

    #[test]
    fn the_same_revision_keeps_its_backoff() {
        let mut state = SyncState::new("repo", "main");
        state.record_failure(now_secs(), "bad");
        assert!(!state.supersede_backoff("bad"));
        assert!(state.backoff_remaining(now_secs()) > 0);
    }

    #[test]
    fn a_clock_that_jumped_back_cannot_stretch_the_pause() {
        let mut state = SyncState::new("repo", "main");
        state.record_failure(100_000, "a");
        // The wall clock now claims an hour earlier than the failure.
        assert!(state.backoff_remaining(96_400) <= BACKOFF_MAX_SECS);
    }
}
