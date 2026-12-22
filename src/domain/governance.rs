//! Governance domain values: policy documents, windows, decisions and
//! deterministic plan digests (P1).
//!
//! Parsing and evaluation are pure; reading a policy file and persisting
//! approvals live in infrastructure adapters.

use chrono::{Datelike, Duration as ChronoDuration, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::str::FromStr;

use crate::domain::actor::Actor;
use crate::domain::errors::NodError;
use crate::domain::host::HostEntity;
use crate::domain::policy::glob_match;
use crate::domain::provider::{Change, ChangeKind};
use crate::domain::time::Timestamp;

/// What a matching policy rule allows, denies or requires.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PolicyEffect {
    /// Allow the operation.
    #[default]
    Allow,
    /// Deny the operation.
    Deny,
    /// Allow only with an approval bound to the operation's plan.
    RequireApproval,
}

/// Day names accepted in a maintenance window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "PascalCase")]
pub enum WindowDay {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl WindowDay {
    fn weekday(self) -> Weekday {
        match self {
            WindowDay::Mon => Weekday::Mon,
            WindowDay::Tue => Weekday::Tue,
            WindowDay::Wed => Weekday::Wed,
            WindowDay::Thu => Weekday::Thu,
            WindowDay::Fri => Weekday::Fri,
            WindowDay::Sat => Weekday::Sat,
            WindowDay::Sun => Weekday::Sun,
        }
    }

    fn matches(self, date: chrono::NaiveDate) -> bool {
        date.weekday() == self.weekday()
    }
}

/// One same-day maintenance window in an IANA timezone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WindowRule {
    /// Days the window is open.
    pub days: Vec<WindowDay>,
    /// Opening local time (`HH:MM`, inclusive).
    pub start: String,
    /// Closing local time (`HH:MM`, exclusive; must be after `start`).
    pub end: String,
    /// IANA timezone name, e.g. `Europe/Berlin`.
    pub timezone: String,
}

fn parse_hh_mm(value: &str) -> Option<NaiveTime> {
    let bytes = value.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    let hour: u32 = value[0..2].parse().ok()?;
    let minute: u32 = value[3..5].parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    NaiveTime::from_hms_opt(hour, minute, 0)
}

impl WindowRule {
    fn timezone(&self) -> Option<Tz> {
        Tz::from_str(&self.timezone).ok()
    }

    fn times(&self) -> Option<(NaiveTime, NaiveTime)> {
        Some((parse_hh_mm(&self.start)?, parse_hh_mm(&self.end)?))
    }

    fn validate(&self) -> Result<(), String> {
        if self.days.is_empty() {
            return Err("window must list at least one day".to_string());
        }
        let Some((start, end)) = self.times() else {
            return Err(format!(
                "window start/end must use HH:MM, got {:?}..{:?}",
                self.start, self.end
            ));
        };
        if end <= start {
            return Err(format!(
                "window end {} must be after start {}",
                self.end, self.start
            ));
        }
        if self.timezone().is_none() {
            return Err(format!("unknown timezone '{}'", self.timezone));
        }
        Ok(())
    }

    /// Whether the window is open at `now`.
    pub fn is_open(&self, now: Timestamp) -> bool {
        let (Some(tz), Some((start, end))) = (self.timezone(), self.times()) else {
            return false;
        };
        let local = now.with_timezone(&tz);
        if !self.days.iter().any(|day| day.matches(local.date_naive())) {
            return false;
        }
        let time = local.time();
        time >= start && time < end
    }

    /// The next time this window opens, or `None` when it never will.
    ///
    /// When the window is currently open, `now` is returned: it is already
    /// open. Otherwise the next matching day's opening time is returned.
    pub fn next_open(&self, now: Timestamp) -> Option<Timestamp> {
        if self.is_open(now) {
            return Some(now);
        }
        let (tz, start) = (self.timezone()?, self.times()?.0);
        let local_now = now.with_timezone(&tz);
        let today = local_now.date_naive();
        for offset in 0..=7 {
            let date = today + ChronoDuration::days(offset);
            if !self.days.iter().any(|day| day.matches(date)) {
                continue;
            }
            let naive = date.and_time(start);
            let candidate = match tz.from_local_datetime(&naive) {
                chrono::LocalResult::Single(value) => value,
                chrono::LocalResult::Ambiguous(first, second) => first.min(second),
                chrono::LocalResult::None => continue,
            };
            let candidate = candidate.with_timezone(&Utc);
            if candidate > now {
                return Some(candidate);
            }
        }
        None
    }
}

/// Host dimensions a policy scope rule can restrict.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyScopeRule {
    /// Host name globs; at least one must match each host.
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Tags; each host must carry at least one listed tag.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Roles; each host's role must equal one listed role.
    #[serde(default)]
    pub roles: Vec<String>,
}

impl PolicyScopeRule {
    /// Whether this rule matches every host in `hosts`.
    ///
    /// An unrestricted scope matches any set, including an empty one. A
    /// restricted scope never matches an empty host set.
    pub fn matches(&self, hosts: &[PolicyHost]) -> bool {
        let restricted = !self.hosts.is_empty() || !self.tags.is_empty() || !self.roles.is_empty();
        if !restricted {
            return true;
        }
        if hosts.is_empty() {
            return false;
        }
        hosts.iter().all(|host| {
            let host_ok = self.hosts.is_empty()
                || self
                    .hosts
                    .iter()
                    .any(|pattern| glob_match(pattern, &host.name));
            let tag_ok = self.tags.is_empty()
                || self
                    .tags
                    .iter()
                    .any(|wanted| host.tags.iter().any(|tag| tag == wanted));
            let role_ok =
                self.roles.is_empty() || self.roles.iter().any(|wanted| wanted == &host.role);
            host_ok && tag_ok && role_ok
        })
    }
}

/// One rule in a policy document; rules are evaluated in file order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyRule {
    /// Stable rule identifier.
    pub id: String,
    /// Actor patterns (`*`, `user:`, `uid:`, `group:`); non-empty.
    pub actors: Vec<String>,
    /// Capability globs; non-empty.
    pub capabilities: Vec<String>,
    /// Optional host scope restriction.
    #[serde(default)]
    pub scope: Option<PolicyScopeRule>,
    /// Decision when the rule matches.
    pub effect: PolicyEffect,
    /// Require a plan hash for destructive operations.
    #[serde(default)]
    pub require_plan: bool,
    /// Maximum number of resolved hosts.
    #[serde(default)]
    pub max_hosts: Option<u32>,
    /// Maintenance windows; empty means always open.
    #[serde(default)]
    pub windows: Vec<WindowRule>,
    /// Minimum canary hold time in seconds before promoting remaining waves.
    #[serde(default)]
    pub canary_hold_secs: Option<u64>,
    /// Require the canary host to remain healthy before promoting remaining waves.
    #[serde(default)]
    pub require_canary_healthy: bool,
}

impl PolicyRule {
    fn matches(&self, actor: &Actor, capability: &str, hosts: &[PolicyHost]) -> bool {
        self.matches_with_scope(actor, capability, hosts, true)
    }

    /// Matches actor and capability; `check_scope` controls whether the host
    /// scope restriction participates. Daemon control authorization ignores
    /// host scope because the operation layer enforces it client-side.
    fn matches_with_scope(
        &self,
        actor: &Actor,
        capability: &str,
        hosts: &[PolicyHost],
        check_scope: bool,
    ) -> bool {
        self.actors.iter().any(|pattern| actor.matches(pattern))
            && self
                .capabilities
                .iter()
                .any(|pattern| glob_match(pattern, capability))
            && (!check_scope || self.scope.as_ref().is_none_or(|scope| scope.matches(hosts)))
    }
}

/// One resolved host as seen by policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyHost {
    /// Host name.
    pub name: String,
    /// Host tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Host role label.
    pub role: String,
}

impl PolicyHost {
    /// Projects a discovered host onto the policy shape.
    pub fn from_host(host: &HostEntity) -> Self {
        Self {
            name: host.name.clone(),
            tags: host.tags.clone(),
            role: host.role.to_str(),
        }
    }
}

/// Constraints a policy attaches to an allowed request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyConstraints {
    /// Whether a plan hash is required.
    #[serde(default)]
    pub plan_required: bool,
    /// Maximum allowed resolved host count.
    #[serde(default)]
    pub max_hosts: Option<u32>,
    /// Minimum canary hold seconds required by policy.
    #[serde(default)]
    pub canary_hold_secs: Option<u64>,
    /// Whether policy requires the canary host to be healthy before promotion.
    #[serde(default)]
    pub require_canary_healthy: bool,
}

impl PolicyConstraints {
    /// Combines caller-supplied canary gate options with policy constraints.
    ///
    /// The hold is a minimum (`max`), and the health requirement is additive
    /// (`||`): policy may tighten a rollout but never weaken it.
    pub fn effective_canary_gate(
        &self,
        cli_hold_secs: u64,
        cli_require_healthy: bool,
    ) -> (u64, bool) {
        (
            cli_hold_secs.max(self.canary_hold_secs.unwrap_or(0)),
            cli_require_healthy || self.require_canary_healthy,
        )
    }
}

/// Request evaluated against a policy document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyRequest {
    /// Authenticated actor.
    pub actor: Actor,
    /// Capability id, e.g. `deploy_apply`.
    pub capability: String,
    /// Resolved hosts; empty for hostless operations.
    #[serde(default)]
    pub hosts: Vec<PolicyHost>,
    /// Wall-clock evaluation time.
    pub now: Timestamp,
}

/// Result of evaluating a policy request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    /// Allowed with constraints.
    Allow {
        /// Effective constraints.
        constraints: PolicyConstraints,
    },
    /// Allowed only with an approval bound to the plan.
    RequireApproval {
        /// Effective constraints.
        constraints: PolicyConstraints,
    },
    /// Denied with a stable code and optional retry time.
    Deny {
        /// Stable machine code (`policy.denied`, `policy.window_closed`,
        /// `policy.max_hosts`).
        code: String,
        /// Human reason.
        reason: String,
        /// When to retry, for window closures.
        #[serde(default)]
        retry_at: Option<Timestamp>,
    },
}

/// A parsed and validated policy document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyDocument {
    /// Document schema version; only 1 is supported.
    #[serde(default = "default_policy_version")]
    pub version: u32,
    /// Effect when no rule matches.
    #[serde(default)]
    pub default: PolicyEffect,
    /// Actor patterns allowed to create approvals.
    #[serde(default)]
    pub approvers: Vec<String>,
    /// Rules evaluated first-match in file order.
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
}

fn default_policy_version() -> u32 {
    1
}

impl Default for PolicyDocument {
    fn default() -> Self {
        Self {
            version: 1,
            default: PolicyEffect::Allow,
            approvers: Vec::new(),
            rules: Vec::new(),
        }
    }
}

impl PolicyDocument {
    /// Parses and validates a TOML policy document.
    pub fn from_toml_str(raw: &str) -> Result<Self, NodError> {
        let document: PolicyDocument = toml::from_str(raw)
            .map_err(|error| NodError::config_parse(format!("invalid policy document: {error}")))?;
        document.validate()?;
        Ok(document)
    }

    /// Validates structural invariants.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.version != 1 {
            return Err(NodError::config(format!(
                "unsupported policy version {} (expected 1)",
                self.version
            )));
        }
        for approver in &self.approvers {
            if approver.trim().is_empty() {
                return Err(NodError::config(
                    "policy approver pattern must not be empty",
                ));
            }
            if !Actor::is_valid_pattern(approver) {
                return Err(NodError::config(format!(
                    "policy approver pattern '{approver}' is invalid"
                )));
            }
        }
        let mut ids = std::collections::BTreeSet::new();
        for rule in &self.rules {
            if rule.id.trim().is_empty() {
                return Err(NodError::config("policy rule id must not be empty"));
            }
            if !ids.insert(rule.id.clone()) {
                return Err(NodError::config(format!(
                    "duplicate policy rule id '{}'",
                    rule.id
                )));
            }
            if rule.actors.is_empty() {
                return Err(NodError::config(format!(
                    "policy rule '{}' must list at least one actor",
                    rule.id
                )));
            }
            if rule.actors.iter().any(|pattern| pattern.trim().is_empty()) {
                return Err(NodError::config(format!(
                    "policy rule '{}' has an empty actor pattern",
                    rule.id
                )));
            }
            if let Some(pattern) = rule
                .actors
                .iter()
                .find(|pattern| !Actor::is_valid_pattern(pattern))
            {
                return Err(NodError::config(format!(
                    "policy rule '{}' has invalid actor pattern '{pattern}'",
                    rule.id
                )));
            }
            if rule.capabilities.is_empty() {
                return Err(NodError::config(format!(
                    "policy rule '{}' must list at least one capability",
                    rule.id
                )));
            }
            if rule
                .capabilities
                .iter()
                .any(|pattern| pattern.trim().is_empty())
            {
                return Err(NodError::config(format!(
                    "policy rule '{}' has an empty capability pattern",
                    rule.id
                )));
            }
            if rule.require_plan
                && rule.capabilities.iter().any(|pattern| {
                    glob_match(pattern, "rollback_apply")
                        || glob_match(pattern, "provider_rollback")
                })
            {
                return Err(NodError::config(format!(
                    "policy rule '{}' sets require_plan but matches 'rollback_apply' or 'provider_rollback', which cannot be bound to a plan hash",
                    rule.id
                )));
            }
            for window in &rule.windows {
                window.validate().map_err(|reason| {
                    NodError::config(format!("policy rule '{}': {reason}", rule.id))
                })?;
            }
        }
        Ok(())
    }

    /// Evaluates the request: first matching rule in file order, else the
    /// document default.
    pub fn evaluate(&self, request: &PolicyRequest) -> PolicyDecision {
        self.evaluate_with_scope(request, true)
    }

    /// Evaluates actor, capability and windows while ignoring host scope.
    ///
    /// Used by daemon control-socket authorization: the operation layer
    /// already enforces host scope for client calls, so a host-scoped rule
    /// such as `capabilities = ["daemon_trigger"], scope.hosts = ["web-*"]`
    /// still authorizes the actor at the socket. Actor, capability, windows,
    /// effect and constraints are evaluated exactly as in [`Self::evaluate`];
    /// `max_hosts` sees an empty host list and therefore passes.
    pub fn evaluate_unscoped(
        &self,
        actor: &Actor,
        capability: &str,
        now: Timestamp,
    ) -> PolicyDecision {
        let request = PolicyRequest {
            actor: actor.clone(),
            capability: capability.to_string(),
            hosts: Vec::new(),
            now,
        };
        self.evaluate_with_scope(&request, false)
    }

    fn evaluate_with_scope(&self, request: &PolicyRequest, check_scope: bool) -> PolicyDecision {
        let matching = self.rules.iter().find(|rule| {
            rule.matches_with_scope(
                &request.actor,
                &request.capability,
                &request.hosts,
                check_scope,
            )
        });
        let Some(rule) = matching else {
            return decision_for_effect(self.default, PolicyConstraints::default(), "default");
        };

        if !rule.windows.is_empty()
            && !rule
                .windows
                .iter()
                .any(|window| window.is_open(request.now))
        {
            let retry_at = rule
                .windows
                .iter()
                .filter_map(|window| window.next_open(request.now))
                .min();
            return PolicyDecision::Deny {
                code: "policy.window_closed".to_string(),
                reason: format!(
                    "capability '{}' is outside the maintenance window of rule '{}'",
                    request.capability, rule.id
                ),
                retry_at,
            };
        }

        if let Some(limit) = rule.max_hosts {
            if request.hosts.len() as u32 > limit {
                return PolicyDecision::Deny {
                    code: "policy.max_hosts".to_string(),
                    reason: format!(
                        "rule '{}' allows at most {} host(s), request targets {}",
                        rule.id,
                        limit,
                        request.hosts.len()
                    ),
                    retry_at: None,
                };
            }
        }

        let constraints = PolicyConstraints {
            plan_required: rule.require_plan,
            max_hosts: rule.max_hosts,
            canary_hold_secs: rule.canary_hold_secs,
            require_canary_healthy: rule.require_canary_healthy,
        };
        decision_for_effect(rule.effect, constraints, &rule.id)
    }
}

/// A mandatory system policy combined with an optional local policy (H2).
///
/// Evaluation is a strict conjunction: every document must allow. Hard denies
/// win in document order (system first); if no hard deny applies but one or
/// more maintenance windows are closed, the request is refused with the
/// latest `next_open` across the closed windows. Constraints combine as
/// tightenings, and approver authority always comes from the highest
/// precedence document present (system when present, else local).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PolicySet {
    /// Mandatory system policy (`/etc/nod/policy.toml`).
    pub system: Option<PolicyDocument>,
    /// Local policy (`--policy`/`NOD_POLICY`/`.nod.toml`).
    pub local: Option<PolicyDocument>,
}

impl PolicySet {
    /// Builds a policy set from optional system and local documents.
    pub fn new(system: Option<PolicyDocument>, local: Option<PolicyDocument>) -> Self {
        Self { system, local }
    }

    /// Wraps a single document as the local layer.
    pub fn from_document(document: PolicyDocument) -> Self {
        Self {
            system: None,
            local: Some(document),
        }
    }

    /// Whether neither layer is configured.
    pub fn is_empty(&self) -> bool {
        self.system.is_none() && self.local.is_none()
    }

    /// Whether a mandatory system policy is present.
    pub fn has_system(&self) -> bool {
        self.system.is_some()
    }

    /// Documents in evaluation order (system first).
    pub fn documents(&self) -> impl Iterator<Item = &PolicyDocument> {
        self.system.iter().chain(self.local.iter())
    }

    /// Approver patterns from the highest-precedence document.
    pub fn approvers(&self) -> &[String] {
        if let Some(system) = &self.system {
            &system.approvers
        } else if let Some(local) = &self.local {
            &local.approvers
        } else {
            &[]
        }
    }

    /// Evaluates the request across all documents.
    pub fn evaluate(&self, request: &PolicyRequest) -> PolicyDecision {
        self.evaluate_with_scope(request, true)
    }

    /// Evaluates actor, capability and windows while ignoring host scope.
    pub fn evaluate_unscoped(
        &self,
        actor: &Actor,
        capability: &str,
        now: Timestamp,
    ) -> PolicyDecision {
        let request = PolicyRequest {
            actor: actor.clone(),
            capability: capability.to_string(),
            hosts: Vec::new(),
            now,
        };
        self.evaluate_with_scope(&request, false)
    }

    fn evaluate_with_scope(&self, request: &PolicyRequest, check_scope: bool) -> PolicyDecision {
        let mut constraints = PolicyConstraints::default();
        let mut requires_approval = false;
        let mut closed_windows: Vec<Option<Timestamp>> = Vec::new();
        let mut first_window_reason: Option<String> = None;

        for document in self.documents() {
            match document.evaluate_with_scope(request, check_scope) {
                PolicyDecision::Deny {
                    code,
                    reason,
                    retry_at,
                } if code == "policy.window_closed" => {
                    if first_window_reason.is_none() {
                        first_window_reason = Some(reason);
                    }
                    closed_windows.push(retry_at);
                }
                PolicyDecision::Deny {
                    code,
                    reason,
                    retry_at,
                } => {
                    return PolicyDecision::Deny {
                        code,
                        reason,
                        retry_at,
                    };
                }
                PolicyDecision::Allow {
                    constraints: current,
                } => {
                    merge_constraints(&mut constraints, &current);
                }
                PolicyDecision::RequireApproval {
                    constraints: current,
                } => {
                    requires_approval = true;
                    merge_constraints(&mut constraints, &current);
                }
            }
        }

        if !closed_windows.is_empty() {
            let latest = closed_windows.into_iter().flatten().max();
            return PolicyDecision::Deny {
                code: "policy.window_closed".to_string(),
                reason: first_window_reason.unwrap_or_else(|| {
                    "request is outside a policy maintenance window".to_string()
                }),
                retry_at: latest,
            };
        }

        if requires_approval {
            PolicyDecision::RequireApproval { constraints }
        } else {
            PolicyDecision::Allow { constraints }
        }
    }
}

impl From<PolicyDocument> for PolicySet {
    fn from(document: PolicyDocument) -> Self {
        Self::from_document(document)
    }
}

fn merge_constraints(target: &mut PolicyConstraints, current: &PolicyConstraints) {
    target.plan_required |= current.plan_required;
    target.max_hosts = match (target.max_hosts, current.max_hosts) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    };
    target.canary_hold_secs = match (target.canary_hold_secs, current.canary_hold_secs) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    };
    target.require_canary_healthy |= current.require_canary_healthy;
}

fn decision_for_effect(
    effect: PolicyEffect,
    constraints: PolicyConstraints,
    origin: &str,
) -> PolicyDecision {
    match effect {
        PolicyEffect::Allow => PolicyDecision::Allow { constraints },
        PolicyEffect::RequireApproval => PolicyDecision::RequireApproval { constraints },
        PolicyEffect::Deny => PolicyDecision::Deny {
            code: "policy.denied".to_string(),
            reason: format!("operation denied by policy ({origin})"),
            retry_at: None,
        },
    }
}

/// Deterministic SHA-256 over canonical JSON, formatted as `sha256:<hex>`.
pub fn plan_hash<T: Serialize>(value: &T) -> String {
    let value = serde_json::to_value(value).unwrap_or(serde_json::Value::Null);
    let canonical = canonicalize(value);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("sha256:{hex}")
}

fn canonicalize(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(String, serde_json::Value)> = map.into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut sorted = serde_json::Map::new();
            for (key, value) in entries {
                sorted.insert(key, canonicalize(value));
            }
            serde_json::Value::Object(sorted)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize).collect())
        }
        other => other,
    }
}

/// One host's closure pair in a deploy or sync plan digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanHostDigest {
    /// Host name.
    pub host: String,
    /// Live closure before the plan, when known.
    #[serde(default)]
    pub current_closure: Option<String>,
    /// Closure the plan would activate.
    #[serde(default)]
    pub target_closure: Option<String>,
}

/// Digest input for `deploy_apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeployPlanDigest {
    /// Capability id.
    pub capability: String,
    /// Deployment action.
    pub action: String,
    /// Hosts sorted by name.
    pub hosts: Vec<PlanHostDigest>,
}

impl DeployPlanDigest {
    /// Builds a digest with hosts sorted deterministically.
    pub fn new(action: impl Into<String>, mut hosts: Vec<PlanHostDigest>) -> Self {
        hosts.sort_by(|left, right| left.host.cmp(&right.host));
        Self {
            capability: "deploy_apply".to_string(),
            action: action.into(),
            hosts,
        }
    }
}

/// Digest input for `sync_apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncPlanDigest {
    /// Revision the cycle reconciles.
    pub revision: String,
    /// Hosts sorted by name.
    pub hosts: Vec<PlanHostDigest>,
    /// Rollout strategy name.
    pub strategy: String,
    /// Batch size.
    pub batch_size: usize,
    /// Maximum in-flight hosts.
    pub concurrency: usize,
    /// Abort on first failure.
    pub fail_fast: bool,
    /// Attempt rollback on failure.
    pub auto_rollback: bool,
}

impl SyncPlanDigest {
    /// Builds a digest with hosts sorted deterministically.
    pub fn new(
        revision: impl Into<String>,
        mut hosts: Vec<PlanHostDigest>,
        strategy: impl Into<String>,
        batch_size: usize,
        concurrency: usize,
        fail_fast: bool,
        auto_rollback: bool,
    ) -> Self {
        hosts.sort_by(|left, right| left.host.cmp(&right.host));
        Self {
            revision: revision.into(),
            hosts,
            strategy: strategy.into(),
            batch_size,
            concurrency,
            fail_fast,
            auto_rollback,
        }
    }
}

/// One provider change in a provider plan digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderChangeDigest {
    /// Change kind (`create`, `update`, `delete`).
    pub kind: String,
    /// Whether the fleet owns the resource.
    pub owned: bool,
    /// Whether applying it destroys state.
    pub destructive: bool,
    /// Resource kind.
    pub resource_kind: String,
    /// Resource id.
    pub resource_id: String,
    /// Provider-specific attributes.
    pub attributes: serde_json::Value,
}

/// Digest input for `provider_apply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderPlanDigest {
    /// Provider name.
    pub provider: String,
    /// Planned changes, sorted deterministically.
    pub changes: Vec<ProviderChangeDigest>,
}

impl ProviderPlanDigest {
    /// Builds a digest from planned changes.
    pub fn from_changes(provider: impl Into<String>, changes: &[Change]) -> Self {
        let mut digest_changes: Vec<ProviderChangeDigest> = changes
            .iter()
            .map(|change| ProviderChangeDigest {
                kind: match change.kind {
                    ChangeKind::Create => "create".to_string(),
                    ChangeKind::Update => "update".to_string(),
                    ChangeKind::Delete => "delete".to_string(),
                },
                owned: change.owned,
                destructive: change.destructive,
                resource_kind: change.resource.kind.clone(),
                resource_id: change.resource.id.clone(),
                attributes: change.resource.attributes.clone(),
            })
            .collect();
        digest_changes.sort_by(|left, right| {
            (&left.resource_kind, &left.resource_id, &left.kind).cmp(&(
                &right.resource_kind,
                &right.resource_id,
                &right.kind,
            ))
        });
        Self {
            provider: provider.into(),
            changes: digest_changes,
        }
    }

    /// Hash of this digest.
    pub fn hash(&self) -> String {
        plan_hash(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::time::from_unix_secs;
    use chrono::TimeZone;

    fn policy(raw: &str) -> PolicyDocument {
        PolicyDocument::from_toml_str(raw).unwrap()
    }

    fn host(name: &str, tags: &[&str], role: &str) -> PolicyHost {
        PolicyHost {
            name: name.to_string(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            role: role.to_string(),
        }
    }

    fn actor(uid: u32, user: &str, groups: &[&str]) -> Actor {
        Actor {
            uid,
            user: user.to_string(),
            groups: groups.iter().map(|group| group.to_string()).collect(),

            agent: None,
        }
    }

    fn request(actor: Actor, capability: &str, hosts: Vec<PolicyHost>) -> PolicyRequest {
        PolicyRequest {
            actor,
            capability: capability.to_string(),
            hosts,
            now: from_unix_secs(1_700_000_000),
        }
    }

    const BASIC: &str = r#"
version = 1
default = "deny"
approvers = ["user:alice"]

[[rules]]
id = "ops-deploy"
actors = ["group:ops"]
capabilities = ["deploy_*"]
effect = "allow"
require_plan = true
max_hosts = 2

[[rules]]
id = "readonly"
actors = ["*"]
capabilities = ["fleet_status", "fleet_*"]
effect = "allow"
"#;

    #[test]
    fn first_matching_rule_wins_and_default_applies_when_none_matches() {
        let doc = policy(BASIC);
        let ops = actor(1000, "bob", &["ops"]);
        let decision = doc.evaluate(&request(
            ops.clone(),
            "deploy_apply",
            vec![host("a", &[], "server")],
        ));
        assert!(matches!(
            decision,
            PolicyDecision::Allow { constraints } if constraints.plan_required && constraints.max_hosts == Some(2)
        ));

        let decision = doc.evaluate(&request(ops, "provider_apply", vec![]));
        assert!(matches!(
            decision,
            PolicyDecision::Deny { code, .. } if code == "policy.denied"
        ));
    }

    #[test]
    fn capability_globs_and_actor_patterns_match() {
        let doc = policy(BASIC);
        let ops = actor(1000, "bob", &["ops"]);
        assert!(matches!(
            doc.evaluate(&request(ops.clone(), "deploy_apply", vec![])),
            PolicyDecision::Allow { .. }
        ));
        assert!(matches!(
            doc.evaluate(&request(ops, "deploy_other", vec![])),
            PolicyDecision::Allow { .. }
        ));
        assert!(matches!(
            doc.evaluate(&request(actor(1001, "eve", &[]), "fleet_status", vec![])),
            PolicyDecision::Allow { .. }
        ));
        assert!(matches!(
            doc.evaluate(&request(actor(1001, "eve", &[]), "provider_apply", vec![])),
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn scope_requires_every_host_to_match_every_dimension() {
        let scope = PolicyScopeRule {
            hosts: vec!["web-*".to_string()],
            tags: vec!["prod".to_string()],
            roles: vec!["server".to_string()],
        };
        assert!(scope.matches(&[
            host("web-01", &["prod"], "server"),
            host("web-02", &["prod", "edge"], "server"),
        ]));
        assert!(!scope.matches(&[
            host("web-01", &["prod"], "server"),
            host("web-02", &["staging"], "server"),
        ]));
        assert!(!scope.matches(&[]));
        assert!(PolicyScopeRule::default().matches(&[]));
    }

    #[test]
    fn max_hosts_is_a_deny_with_its_own_code() {
        let doc = policy(BASIC);
        let ops = actor(1000, "bob", &["ops"]);
        let hosts = vec![
            host("a", &[], "server"),
            host("b", &[], "server"),
            host("c", &[], "server"),
        ];
        let decision = doc.evaluate(&request(ops, "deploy_apply", hosts));
        assert!(matches!(
            decision,
            PolicyDecision::Deny { code, .. } if code == "policy.max_hosts"
        ));
    }

    #[test]
    fn windows_evaluate_timezone_and_next_open() {
        let window = WindowRule {
            days: vec![WindowDay::Mon],
            start: "02:00".to_string(),
            end: "04:00".to_string(),
            timezone: "Europe/Berlin".to_string(),
        };
        // Monday 2023-11-13 02:30 Berlin = 01:30 UTC
        let open = Utc.with_ymd_and_hms(2023, 11, 13, 1, 30, 0).unwrap();
        let closed = Utc.with_ymd_and_hms(2023, 11, 13, 4, 0, 0).unwrap();
        assert!(window.is_open(open));
        assert!(!window.is_open(closed));
        let next = window.next_open(closed).unwrap();
        // Next Monday 2023-11-20 02:00 Berlin = 01:00 UTC
        assert_eq!(next, Utc.with_ymd_and_hms(2023, 11, 20, 1, 0, 0).unwrap());
    }

    #[test]
    fn closed_window_returns_window_closed_and_retry_at() {
        let doc = policy(
            r#"
[[rules]]
id = "maintenance"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "allow"
windows = [{ days = ["Mon"], start = "02:00", end = "04:00", timezone = "Europe/Berlin" }]
"#,
        );
        let now = Utc.with_ymd_and_hms(2023, 11, 13, 5, 0, 0).unwrap();
        let decision = doc.evaluate(&PolicyRequest {
            actor: actor(1, "a", &[]),
            capability: "deploy_apply".to_string(),
            hosts: vec![],
            now,
        });
        match decision {
            PolicyDecision::Deny { code, retry_at, .. } => {
                assert_eq!(code, "policy.window_closed");
                assert_eq!(
                    retry_at,
                    Some(Utc.with_ymd_and_hms(2023, 11, 20, 1, 0, 0).unwrap())
                );
            }
            other => panic!("unexpected decision: {other:?}"),
        }
    }

    #[test]
    fn open_window_allows_the_request() {
        let doc = policy(
            r#"
[[rules]]
id = "maintenance"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "allow"
windows = [{ days = ["Mon"], start = "02:00", end = "04:00", timezone = "Europe/Berlin" }]
"#,
        );
        let now = Utc.with_ymd_and_hms(2023, 11, 13, 1, 30, 0).unwrap();
        let decision = doc.evaluate(&PolicyRequest {
            actor: actor(1, "a", &[]),
            capability: "deploy_apply".to_string(),
            hosts: vec![],
            now,
        });
        assert!(matches!(decision, PolicyDecision::Allow { .. }));
    }

    #[test]
    fn canary_constraints_combine_as_minimum_and_requirement() {
        let constraints = PolicyConstraints {
            canary_hold_secs: Some(30),
            require_canary_healthy: true,
            ..Default::default()
        };
        assert_eq!(constraints.effective_canary_gate(10, false), (30, true));
        assert_eq!(constraints.effective_canary_gate(60, false), (60, true));
        assert_eq!(constraints.effective_canary_gate(10, true), (30, true));

        let empty = PolicyConstraints::default();
        assert_eq!(empty.effective_canary_gate(0, false), (0, false));
        assert_eq!(empty.effective_canary_gate(5, true), (5, true));
    }

    #[test]
    fn validation_rejects_unknown_fields_and_bad_windows() {
        assert!(PolicyDocument::from_toml_str("version = 2").is_err());
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"x\"\nactors = []\ncapabilities = [\"a\"]\neffect = \"allow\"\n"
        )
        .is_err());
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"x\"\nactors = [\"*\"]\ncapabilities = [\"a\"]\neffect = \"allow\"\nwindows = [{ days = [\"Mon\"], start = \"04:00\", end = \"02:00\", timezone = \"UTC\" }]\n"
        )
        .is_err());
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"x\"\nactors = [\"*\"]\ncapabilities = [\"a\"]\neffect = \"allow\"\nunknown = true\n"
        )
        .is_err());
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"x\"\nactors = [\"alice\"]\ncapabilities = [\"a\"]\neffect = \"allow\"\n"
        )
        .is_err());
        assert!(PolicyDocument::from_toml_str("approvers = [\"user:\"]\n").is_err());
    }

    #[test]
    fn plan_hash_is_deterministic_and_changes_with_content() {
        let a = DeployPlanDigest::new(
            "switch",
            vec![
                PlanHostDigest {
                    host: "b".into(),
                    current_closure: Some("/old-b".into()),
                    target_closure: Some("/new-b".into()),
                },
                PlanHostDigest {
                    host: "a".into(),
                    current_closure: Some("/old-a".into()),
                    target_closure: Some("/new-a".into()),
                },
            ],
        );
        let b = DeployPlanDigest::new(
            "switch",
            vec![
                PlanHostDigest {
                    host: "a".into(),
                    current_closure: Some("/old-a".into()),
                    target_closure: Some("/new-a".into()),
                },
                PlanHostDigest {
                    host: "b".into(),
                    current_closure: Some("/old-b".into()),
                    target_closure: Some("/new-b".into()),
                },
            ],
        );
        assert_eq!(a, b);
        let hash_a = plan_hash(&a);
        assert!(hash_a.starts_with("sha256:"));
        assert_eq!(hash_a.len(), 7 + 64);

        let mut changed = a.clone();
        changed.hosts[0].target_closure = Some("/different".into());
        assert_ne!(plan_hash(&a), plan_hash(&changed));
    }

    #[test]
    fn provider_digest_changes_when_attributes_or_destructive_flag_change() {
        let change = Change {
            kind: ChangeKind::Create,
            owned: true,
            destructive: false,
            resource: crate::domain::provider::DesiredResource {
                kind: "dns.record".into(),
                id: "one".into(),
                attributes: serde_json::json!({"value": "a"}),
            },
        };
        let mut changed = change.clone();
        changed.resource.attributes = serde_json::json!({"value": "b"});
        let first = ProviderPlanDigest::from_changes("cloudflare", &[change]);
        let second = ProviderPlanDigest::from_changes("cloudflare", &[changed]);
        assert_ne!(first.hash(), second.hash());
    }
    #[test]
    fn sync_digest_sorts_hosts_and_changes_with_rollout_options() {
        let host_a = PlanHostDigest {
            host: "a".into(),
            current_closure: Some("/old-a".into()),
            target_closure: Some("/new-a".into()),
        };
        let host_b = PlanHostDigest {
            host: "b".into(),
            current_closure: None,
            target_closure: Some("/new-b".into()),
        };
        let first = SyncPlanDigest::new(
            "abc",
            vec![host_b.clone(), host_a.clone()],
            "batch",
            2,
            4,
            true,
            false,
        );
        let second = SyncPlanDigest::new("abc", vec![host_a, host_b], "batch", 2, 4, true, false);
        assert_eq!(first, second);
        assert_eq!(plan_hash(&first), plan_hash(&second));
        let mut changed = first.clone();
        changed.concurrency = 8;
        assert_ne!(plan_hash(&first), plan_hash(&changed));
        let mut revision = first;
        revision.revision = "def".into();
        assert_ne!(plan_hash(&changed), plan_hash(&revision));
    }

    #[test]
    fn validation_rejects_unknown_timezones_and_duplicate_rule_ids() {
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"x\"\nactors = [\"*\"]\ncapabilities = [\"a\"]\neffect = \"allow\"\nwindows = [{ days = [\"Mon\"], start = \"02:00\", end = \"04:00\", timezone = \"Mars/Olympus\" }]\n"
        )
        .is_err());
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"x\"\nactors = [\"*\"]\ncapabilities = [\"a\"]\neffect = \"allow\"\n[[rules]]\nid = \"x\"\nactors = [\"*\"]\ncapabilities = [\"b\"]\neffect = \"deny\"\n"
        )
        .is_err());
    }

    #[test]
    fn validation_accepts_agent_actor_patterns() {
        let doc = PolicyDocument::from_toml_str(
            r#"
[[rules]]
id = "agents"
actors = ["agent:ci", "agent:*"]
capabilities = ["deploy_apply"]
effect = "allow"
"#,
        )
        .unwrap();
        assert_eq!(doc.rules[0].actors.len(), 2);
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"bad\"\nactors = [\"agent:\"]\ncapabilities = [\"a\"]\neffect = \"allow\"\n"
        )
        .is_err());
    }

    #[test]
    fn policy_set_is_a_strict_conjunction_with_merged_constraints() {
        let system = policy(
            r#"
version = 1
default = "allow"
approvers = ["user:sysadmin"]

[[rules]]
id = "system-deploy"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "allow"
require_plan = true
max_hosts = 3
canary_hold_secs = 30
"#,
        );
        let local = policy(
            r#"
version = 1
default = "allow"
approvers = ["user:local"]

[[rules]]
id = "local-deploy"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "require_approval"
max_hosts = 2
canary_hold_secs = 60
require_canary_healthy = true
"#,
        );
        let set = PolicySet::new(Some(system), Some(local));
        let actor = actor(1, "a", &[]);
        let decision = set.evaluate(&request(actor, "deploy_apply", vec![]));
        match decision {
            PolicyDecision::RequireApproval { constraints } => {
                assert!(constraints.plan_required);
                assert_eq!(constraints.max_hosts, Some(2));
                assert_eq!(constraints.canary_hold_secs, Some(60));
                assert!(constraints.require_canary_healthy);
            }
            other => panic!("expected RequireApproval, got {other:?}"),
        }
        assert_eq!(set.approvers(), ["user:sysadmin".to_string()]);
    }

    #[test]
    fn policy_set_hard_deny_wins_and_window_closed_uses_latest_next_open() {
        let system = policy(
            r#"
version = 1
default = "allow"
[[rules]]
id = "system-deny"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "deny"
"#,
        );
        let local = policy("version = 1\ndefault = \"allow\"\n");
        let set = PolicySet::new(Some(system), Some(local));
        assert!(matches!(
            set.evaluate(&request(actor(1, "a", &[]), "deploy_apply", vec![])),
            PolicyDecision::Deny { code, .. } if code == "policy.denied"
        ));

        let now = Utc.with_ymd_and_hms(2023, 11, 13, 0, 30, 0).unwrap();
        let system = policy(
            r#"
[[rules]]
id = "sys-window"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "allow"
windows = [{ days = ["Mon"], start = "02:00", end = "04:00", timezone = "Europe/Berlin" }]
"#,
        );
        let local = policy(
            r#"
[[rules]]
id = "local-window"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "allow"
windows = [{ days = ["Mon"], start = "03:00", end = "05:00", timezone = "Europe/Berlin" }]
"#,
        );
        let set = PolicySet::new(Some(system), Some(local));
        let decision = set.evaluate(&PolicyRequest {
            actor: actor(1, "a", &[]),
            capability: "deploy_apply".into(),
            hosts: vec![],
            now,
        });
        match decision {
            PolicyDecision::Deny {
                code,
                retry_at: Some(retry_at),
                ..
            } => {
                assert_eq!(code, "policy.window_closed");
                // Both windows are closed at 00:30 UTC (01:30 Europe/Berlin).
                // The system window opens at 02:00 Berlin (01:00 UTC); the
                // local window opens at 03:00 Berlin (02:00 UTC). The request
                // must wait for the latest opening across closed windows.
                assert_eq!(
                    retry_at,
                    Utc.with_ymd_and_hms(2023, 11, 13, 2, 0, 0).unwrap()
                );
            }
            other => panic!("expected window_closed with latest retry_at, got {other:?}"),
        }
    }

    #[test]
    fn policy_set_every_document_must_allow() {
        let allow = policy("version = 1\ndefault = \"allow\"\n");
        let deny = policy("version = 1\ndefault = \"deny\"\n");
        let actor = actor(1, "a", &[]);
        assert!(matches!(
            PolicySet::new(Some(deny.clone()), Some(allow.clone())).evaluate(&request(
                actor.clone(),
                "deploy_apply",
                vec![]
            )),
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            PolicySet::new(Some(allow.clone()), Some(deny)).evaluate(&request(
                actor.clone(),
                "deploy_apply",
                vec![]
            )),
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            PolicySet::new(None, Some(allow.clone())).evaluate(&request(
                actor.clone(),
                "deploy_apply",
                vec![]
            )),
            PolicyDecision::Allow { .. }
        ));
        assert!(matches!(
            PolicySet::new(Some(allow), None).evaluate(&request(actor, "deploy_apply", vec![])),
            PolicyDecision::Allow { .. }
        ));
    }

    #[test]
    fn policy_set_hard_deny_wins_over_a_closed_window() {
        let now = Utc.with_ymd_and_hms(2023, 11, 13, 0, 30, 0).unwrap();
        let window = policy(
            r#"
[[rules]]
id = "window"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "allow"
windows = [{ days = ["Mon"], start = "02:00", end = "04:00", timezone = "Europe/Berlin" }]
"#,
        );
        let deny = policy(
            r#"
[[rules]]
id = "hard-deny"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "deny"
"#,
        );
        let actor = actor(1, "a", &[]);
        for set in [
            PolicySet::new(Some(window.clone()), Some(deny.clone())),
            PolicySet::new(Some(deny), Some(window)),
        ] {
            match set.evaluate(&PolicyRequest {
                actor: actor.clone(),
                capability: "deploy_apply".into(),
                hosts: vec![],
                now,
            }) {
                PolicyDecision::Deny { code, .. } => assert_eq!(code, "policy.denied"),
                other => panic!("expected hard deny, got {other:?}"),
            }
        }
    }

    #[test]
    fn policy_set_approver_authority_falls_back_to_local_without_system() {
        let local = policy("version = 1\napprovers = [\"user:local\"]\n");
        let set = PolicySet::new(None, Some(local));
        assert_eq!(set.approvers(), ["user:local".to_string()]);
        let system = policy("version = 1\napprovers = [\"user:system\"]\n");
        let set = PolicySet::new(
            Some(system),
            Some(policy("version = 1\napprovers = [\"user:local\"]\n")),
        );
        assert_eq!(set.approvers(), ["user:system".to_string()]);
    }

    #[test]
    fn validation_rejects_require_plan_rules_that_match_rollback_apply() {
        for capability in ["rollback_apply", "rollback_*", "*"] {
            let raw = format!(
                "[[rules]]\nid = \"rollback-plan\"\nactors = [\"*\"]\ncapabilities = [\"{capability}\"]\neffect = \"allow\"\nrequire_plan = true\n"
            );
            let error = PolicyDocument::from_toml_str(&raw).unwrap_err();
            assert!(
                error.to_string().contains("rollback_apply"),
                "capability {capability}: {error}"
            );
        }
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"deploy-plan\"\nactors = [\"*\"]\ncapabilities = [\"deploy_apply\"]\neffect = \"allow\"\nrequire_plan = true\n"
        )
        .is_ok());
        assert!(PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"rollback-approval\"\nactors = [\"*\"]\ncapabilities = [\"rollback_apply\"]\neffect = \"require_approval\"\n"
        )
        .is_ok());
        let error = PolicyDocument::from_toml_str(
            "[[rules]]\nid = \"provider-rollback-plan\"\nactors = [\"*\"]\ncapabilities = [\"provider_rollback\"]\neffect = \"allow\"\nrequire_plan = true\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("provider_rollback"), "{error}");
    }

    #[test]
    fn evaluate_unscoped_ignores_host_scope_but_keeps_actor_capability_and_windows() {
        let doc = policy(
            r#"
version = 1
default = "deny"

[[rules]]
id = "scoped-trigger"
actors = ["user:philipp"]
capabilities = ["daemon_trigger"]
scope = { hosts = ["web-*"], tags = ["prod"], roles = ["server"] }
effect = "allow"

[[rules]]
id = "windowed-pause"
actors = ["user:philipp"]
capabilities = ["daemon_pause"]
effect = "allow"
windows = [{ days = ["Mon"], start = "02:00", end = "04:00", timezone = "Europe/Berlin" }]
"#,
        );
        let philipp = actor(1000, "philipp", &["nod"]);
        let now = from_unix_secs(1_700_000_000);

        // Normal evaluation with no resolved hosts does not match the scoped rule.
        let scoped = doc.evaluate(&PolicyRequest {
            actor: philipp.clone(),
            capability: "daemon_trigger".to_string(),
            hosts: Vec::new(),
            now,
        });
        assert!(matches!(
            scoped,
            PolicyDecision::Deny { code, .. } if code == "policy.denied"
        ));

        // Daemon control evaluation ignores host scope and matches the rule.
        let unscoped = doc.evaluate_unscoped(&philipp, "daemon_trigger", now);
        assert!(matches!(unscoped, PolicyDecision::Allow { .. }));
        assert!(matches!(
            doc.evaluate_unscoped(&actor(1001, "other", &[]), "daemon_trigger", now),
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            doc.evaluate_unscoped(&philipp, "daemon_drain", now),
            PolicyDecision::Deny { .. }
        ));

        // Windows still apply when scope is ignored.
        let monday_inside = Utc.with_ymd_and_hms(2023, 11, 13, 1, 30, 0).unwrap();
        let monday_outside = Utc.with_ymd_and_hms(2023, 11, 13, 5, 0, 0).unwrap();
        assert!(matches!(
            doc.evaluate_unscoped(&philipp, "daemon_pause", monday_inside),
            PolicyDecision::Allow { .. }
        ));
        let closed = doc.evaluate_unscoped(&philipp, "daemon_pause", monday_outside);
        assert!(matches!(
            closed,
            PolicyDecision::Deny { code, .. } if code == "policy.window_closed"
        ));
    }

    #[test]
    fn evaluate_unscoped_preserves_require_approval_effect() {
        let doc = policy(
            r#"
version = 1
default = "deny"
[[rules]]
id = "approve-trigger"
actors = ["user:philipp"]
capabilities = ["daemon_trigger"]
effect = "require_approval"
"#,
        );
        let decision = doc.evaluate_unscoped(
            &actor(1000, "philipp", &[]),
            "daemon_trigger",
            from_unix_secs(1_700_000_000),
        );
        assert!(matches!(decision, PolicyDecision::RequireApproval { .. }));
    }
}
