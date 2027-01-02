//! Governance domain values: policy documents, windows, decisions and
//! deterministic plan digests (P1).
//!
//! Parsing and evaluation are pure; reading a policy file and persisting
//! approvals live in infrastructure adapters.

use chrono::{Datelike, Duration as ChronoDuration, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::str::FromStr;

use crate::actor::Actor;
use crate::canonical::canonical_json_without_fields;
use crate::config_layer::OptionPath;
use crate::errors::NodError;
use crate::host::HostEntity;
use crate::identity::{NodeId, NodeKeypair, Nonce, Signature, TrustAnchors};
use crate::policy::glob_match;
use crate::policy_paths::{
    OptionPathPattern, CONFIG_SUBJECT_CAPABILITIES, MAX_CONFIG_POLICY_PATHS,
    MAX_CONFIG_POLICY_SYSTEMS, MAX_POLICY_PATTERNS_PER_RULE, MAX_SURFACE_PATTERN_BYTES,
};
use crate::provider::{Change, ChangeKind};
use crate::time::Timestamp;
use crate::trust::{Principal, TrustError, MAX_CLOCK_SKEW_SECS};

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
    /// Roles; a host matches when it carries any listed role (case-insensitive).
    #[serde(default)]
    pub roles: Vec<String>,
}

impl PolicyScopeRule {
    /// Whether any dimension restricts the scope.
    pub fn restricted(&self) -> bool {
        !self.hosts.is_empty() || !self.tags.is_empty() || !self.roles.is_empty()
    }

    fn matches_host(&self, host: &PolicyHost) -> bool {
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
        let role_ok = self.roles.is_empty()
            || self.roles.iter().any(|wanted| {
                host.roles
                    .iter()
                    .any(|role| role.eq_ignore_ascii_case(wanted))
            });
        host_ok && tag_ok && role_ok
    }

    /// Whether this rule matches every host in `hosts`.
    ///
    /// An unrestricted scope matches any set, including an empty one. A
    /// restricted scope never matches an empty host set.
    pub fn matches(&self, hosts: &[PolicyHost]) -> bool {
        if !self.restricted() {
            return true;
        }
        if hosts.is_empty() {
            return false;
        }
        hosts.iter().all(|host| self.matches_host(host))
    }

    /// Whether any host in `hosts` matches this restricted scope.
    ///
    /// Used by the effect-dependent v2 `deny`/`require_approval` matching.
    pub fn any_host_matches(&self, hosts: &[PolicyHost]) -> bool {
        if !self.restricted() {
            return true;
        }
        hosts.iter().any(|host| self.matches_host(host))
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
    /// Policy v2 surface ids/globs (open ids, 1..=64 bytes each).
    #[serde(
        default,
        deserialize_with = "deserialize_surfaces",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub surfaces: Vec<String>,
    /// Policy v2 option-path patterns (same quoting as `OptionPath::display_dotted`).
    #[serde(
        default,
        deserialize_with = "deserialize_option_paths",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub option_paths: Vec<String>,
}

fn deserialize_surfaces<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.is_empty() {
        return Err(serde::de::Error::custom(
            "policy rule surfaces must not be empty when present",
        ));
    }
    Ok(values)
}

fn deserialize_option_paths<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    if values.is_empty() {
        return Err(serde::de::Error::custom(
            "policy rule option_paths must not be empty when present",
        ));
    }
    Ok(values)
}

enum PolicySubject<'a> {
    Actor(&'a Actor),
    Principal(&'a Principal),
}

impl PolicySubject<'_> {
    fn matches(&self, pattern: &str) -> bool {
        match self {
            PolicySubject::Actor(actor) => actor.matches(pattern),
            PolicySubject::Principal(principal) => principal.matches_pattern(pattern),
        }
    }
}

impl PolicyRule {
    fn surfaces_match(&self, surface: &str) -> bool {
        self.surfaces.is_empty()
            || self
                .surfaces
                .iter()
                .any(|pattern| glob_match(pattern, surface))
    }

    /// `allow` matches only when every subject path lies within some pattern.
    fn paths_allow(&self, paths: &BTreeSet<OptionPath>) -> bool {
        if paths.is_empty() {
            return false;
        }
        paths.iter().all(|path| {
            self.option_paths.iter().any(|pattern| {
                OptionPathPattern::parse(pattern).is_ok_and(|parsed| parsed.within(path))
            })
        })
    }

    /// `deny`/`require_approval` match when any subject path overlaps a pattern.
    fn paths_overlap_any(&self, paths: &BTreeSet<OptionPath>) -> bool {
        paths.iter().any(|path| {
            self.option_paths.iter().any(|pattern| {
                OptionPathPattern::parse(pattern).is_ok_and(|parsed| parsed.overlaps(path))
            })
        })
    }

    /// Matches subject and capability; `check_scope` controls whether the host
    /// scope restriction participates. Daemon control authorization ignores
    /// host scope because the operation layer enforces it client-side.
    ///
    /// `config` is `Some` only for a version-2 document evaluated with a
    /// config subject; v1 documents and v2 requests without a subject use the
    /// v1 host-scope semantics unchanged.
    fn matches_subject(
        &self,
        subject: &PolicySubject<'_>,
        capability: &str,
        hosts: &[PolicyHost],
        check_scope: bool,
        config: Option<&ConfigPolicySubject>,
    ) -> bool {
        if !self.actors.iter().any(|pattern| subject.matches(pattern))
            || !self
                .capabilities
                .iter()
                .any(|pattern| glob_match(pattern, capability))
        {
            return false;
        }
        let Some(config) = config else {
            if !self.surfaces.is_empty() || !self.option_paths.is_empty() {
                return false;
            }
            return !check_scope || self.scope.as_ref().is_none_or(|scope| scope.matches(hosts));
        };
        if !self.surfaces_match(&config.surface) {
            return false;
        }
        let scope_restricted =
            check_scope && self.scope.as_ref().is_some_and(|scope| scope.restricted());
        let paths_restricted = !self.option_paths.is_empty();
        match self.effect {
            PolicyEffect::Allow => {
                if paths_restricted && !self.paths_allow(&config.paths) {
                    return false;
                }
                if scope_restricted {
                    let Some(scope) = self.scope.as_ref() else {
                        return false;
                    };
                    if !scope.matches(&config.systems) {
                        return false;
                    }
                }
                true
            }
            PolicyEffect::Deny | PolicyEffect::RequireApproval => {
                if !paths_restricted && !scope_restricted {
                    return true;
                }
                let path_ok = paths_restricted && self.paths_overlap_any(&config.paths);
                let scope_ok = scope_restricted
                    && self
                        .scope
                        .as_ref()
                        .is_some_and(|scope| scope.any_host_matches(&config.systems));
                path_ok || scope_ok
            }
        }
    }
}

/// Resolved config-layer subject for Policy v2 path/surface matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigPolicySubject {
    /// Surface id (`nixos`).
    pub surface: String,
    /// Resolved systems with inventory tags/roles.
    #[serde(default)]
    pub systems: Vec<PolicyHost>,
    /// Resolved option paths.
    #[serde(default)]
    pub paths: BTreeSet<OptionPath>,
}

impl ConfigPolicySubject {
    /// Builds a bounded subject; refuses instead of truncating.
    pub fn new(
        surface: impl Into<String>,
        mut systems: Vec<PolicyHost>,
        paths: BTreeSet<OptionPath>,
    ) -> Result<Self, NodError> {
        if paths.len() > MAX_CONFIG_POLICY_PATHS || systems.len() > MAX_CONFIG_POLICY_SYSTEMS {
            return Err(NodError::config_layer(
                "config.policy_subject_too_large",
                format!(
                    "policy subject has {} paths (max {}) and {} systems (max {})",
                    paths.len(),
                    MAX_CONFIG_POLICY_PATHS,
                    systems.len(),
                    MAX_CONFIG_POLICY_SYSTEMS
                ),
            ));
        }
        systems.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.tags.cmp(&right.tags))
                .then_with(|| left.roles.cmp(&right.roles))
        });
        systems.dedup();
        Ok(Self {
            surface: surface.into(),
            systems,
            paths,
        })
    }

    /// Number of systems in the subject.
    pub fn system_count(&self) -> usize {
        self.systems.len()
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
    /// Host role labels (open metadata labels).
    #[serde(default)]
    pub roles: Vec<String>,
}

impl PolicyHost {
    /// Projects a discovered host onto the policy shape.
    pub fn from_host(host: &HostEntity) -> Self {
        Self {
            name: host.name.clone(),
            tags: host.tags.clone(),
            roles: host.roles.clone(),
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
    /// Policy v2 config-layer subject (option paths/surface/systems).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ConfigPolicySubject>,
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
        if !(1..=2).contains(&self.version) {
            return Err(NodError::config(format!(
                "unsupported policy version {} (expected 1 or 2)",
                self.version
            )));
        }
        for approver in &self.approvers {
            if approver.trim().is_empty() {
                return Err(NodError::config(
                    "policy approver pattern must not be empty",
                ));
            }
            if !Actor::is_valid_pattern(approver) && !Principal::is_valid_pattern(approver) {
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
            if let Some(pattern) = rule.actors.iter().find(|pattern| {
                !Actor::is_valid_pattern(pattern) && !Principal::is_valid_pattern(pattern)
            }) {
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
                        || glob_match(pattern, "integration_rollback")
                })
            {
                return Err(NodError::config(format!(
                    "policy rule '{}' sets require_plan but matches 'rollback_apply' or 'integration_rollback', which cannot be bound to a plan hash",
                    rule.id
                )));
            }
            for window in &rule.windows {
                window.validate().map_err(|reason| {
                    NodError::config(format!("policy rule '{}': {reason}", rule.id))
                })?;
            }
            if self.version == 1 && (!rule.surfaces.is_empty() || !rule.option_paths.is_empty()) {
                return Err(NodError::config(format!(
                    "policy rule '{}' uses surfaces or option_paths, which requires policy version 2",
                    rule.id
                )));
            }
            if rule.surfaces.len() > MAX_POLICY_PATTERNS_PER_RULE {
                return Err(NodError::config(format!(
                    "policy rule '{}' lists more than {MAX_POLICY_PATTERNS_PER_RULE} surfaces",
                    rule.id
                )));
            }
            for surface in &rule.surfaces {
                if surface.is_empty()
                    || surface.len() > MAX_SURFACE_PATTERN_BYTES
                    || surface.chars().any(char::is_control)
                {
                    return Err(NodError::config(format!(
                        "policy rule '{}' has surface pattern {surface:?} outside 1..={MAX_SURFACE_PATTERN_BYTES} bytes or containing control characters",
                        rule.id
                    )));
                }
            }
            if rule.option_paths.len() > MAX_POLICY_PATTERNS_PER_RULE {
                return Err(NodError::config(format!(
                    "policy rule '{}' lists more than {MAX_POLICY_PATTERNS_PER_RULE} option_paths",
                    rule.id
                )));
            }
            for pattern in &rule.option_paths {
                OptionPathPattern::parse(pattern).map_err(|error| {
                    NodError::config(format!("policy rule '{}': {error}", rule.id))
                })?;
            }
            if (!rule.surfaces.is_empty() || !rule.option_paths.is_empty())
                && !rule.capabilities.iter().any(|pattern| {
                    CONFIG_SUBJECT_CAPABILITIES
                        .iter()
                        .any(|capability| glob_match(pattern, capability))
                })
            {
                return Err(NodError::config(format!(
                    "policy rule '{}' restricts surfaces or option_paths but matches no subject-bearing capability ({})",
                    rule.id,
                    CONFIG_SUBJECT_CAPABILITIES.join(", ")
                )));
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
            config: None,
        };
        self.evaluate_with_scope(&request, false)
    }

    fn evaluate_with_scope(&self, request: &PolicyRequest, check_scope: bool) -> PolicyDecision {
        let subject = PolicySubject::Actor(&request.actor);
        self.evaluate_subject_with_scope(
            &subject,
            &request.capability,
            &request.hosts,
            request.now,
            check_scope,
            request.config.as_ref(),
        )
        .0
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_subject_with_scope(
        &self,
        subject: &PolicySubject<'_>,
        capability: &str,
        hosts: &[PolicyHost],
        now: Timestamp,
        check_scope: bool,
        config: Option<&ConfigPolicySubject>,
    ) -> (PolicyDecision, bool) {
        let effective_config = if self.version >= 2 { config } else { None };
        let matching = self.rules.iter().find(|rule| {
            rule.matches_subject(subject, capability, hosts, check_scope, effective_config)
        });
        let Some(rule) = matching else {
            return (
                decision_for_effect(self.default, PolicyConstraints::default(), "default"),
                false,
            );
        };

        if !rule.windows.is_empty() && !rule.windows.iter().any(|window| window.is_open(now)) {
            let retry_at = rule
                .windows
                .iter()
                .filter_map(|window| window.next_open(now))
                .min();
            return (
                PolicyDecision::Deny {
                    code: "policy.window_closed".to_string(),
                    reason: format!(
                        "capability '{}' is outside the maintenance window of rule '{}'",
                        capability, rule.id
                    ),
                    retry_at,
                },
                true,
            );
        }

        let target_host_count = match (self.version >= 2, effective_config) {
            (true, Some(config)) => config.systems.len(),
            _ => hosts.len(),
        };
        if let Some(limit) = rule.max_hosts {
            if target_host_count as u32 > limit {
                return (
                    PolicyDecision::Deny {
                        code: "policy.max_hosts".to_string(),
                        reason: format!(
                            "rule '{}' allows at most {} host(s), request targets {}",
                            rule.id, limit, target_host_count
                        ),
                        retry_at: None,
                    },
                    true,
                );
            }
        }

        let constraints = PolicyConstraints {
            plan_required: rule.require_plan,
            max_hosts: rule.max_hosts,
            canary_hold_secs: rule.canary_hold_secs,
            require_canary_healthy: rule.require_canary_healthy,
        };
        (
            decision_for_effect(rule.effect, constraints, &rule.id),
            true,
        )
    }
}

/// Signed, versioned, expiring platform/tenant policy layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SignedPolicyLayer {
    /// Monotonic policy version; stale/replayed versions are rejected.
    pub version: u64,
    /// Signed policy document.
    pub policy: PolicyDocument,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry.
    pub expires_at: Timestamp,
    /// Fresh nonce.
    pub nonce: Nonce,
    /// Signer node id (must be a configured policy trust anchor).
    pub signer: NodeId,
    /// Ed25519 signature over all fields except `signature`.
    pub signature: Signature,
}

impl SignedPolicyLayer {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, TrustError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| TrustError::InvalidInput(error.to_string()))
    }

    /// Validates structural fields and the embedded policy document.
    pub fn validate_fields(&self) -> Result<(), TrustError> {
        if self.version == 0 {
            return Err(TrustError::InvalidInput(
                "platform policy version must be greater than zero".into(),
            ));
        }
        self.policy
            .validate()
            .map_err(|error| TrustError::InvalidInput(error.to_string()))?;
        if self.expires_at <= self.issued_at {
            return Err(TrustError::InvalidInput(
                "platform policy expires_at must be after issued_at".into(),
            ));
        }
        if self
            .tenant
            .as_deref()
            .is_some_and(|tenant| tenant.trim().is_empty())
            || self
                .trust_domain
                .as_deref()
                .is_some_and(|domain| domain.trim().is_empty())
        {
            return Err(TrustError::InvalidInput(
                "platform policy tenant/trust_domain must not be empty".into(),
            ));
        }
        Ok(())
    }

    /// Signs the layer with the platform policy key.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), TrustError> {
        if self.signer != keypair.node_id() {
            return Err(TrustError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = keypair.sign(&bytes);
        Ok(())
    }

    /// Verifies signature, anchor, tenant/domain binding, version time window.
    pub fn verify(
        &self,
        anchors: &TrustAnchors,
        expected_tenant: Option<&str>,
        expected_trust_domain: Option<&str>,
        now: Timestamp,
    ) -> Result<(), TrustError> {
        self.validate_fields()?;
        if !anchors.contains(&self.signer) {
            return Err(TrustError::UnknownAnchor);
        }
        let bytes = self.signing_bytes()?;
        if !self.signer.verify(&bytes, &self.signature) {
            return Err(TrustError::InvalidSignature);
        }
        if now < self.issued_at && (self.issued_at - now).num_seconds() > MAX_CLOCK_SKEW_SECS {
            return Err(TrustError::NotYetValid);
        }
        if now >= self.expires_at {
            return Err(TrustError::Expired);
        }
        if let Some(expected) = expected_tenant {
            if self.tenant.as_deref() != Some(expected) {
                return Err(TrustError::WrongTenant);
            }
        }
        if let Some(expected) = expected_trust_domain {
            if self.trust_domain.as_deref() != Some(expected) {
                return Err(TrustError::WrongTrustDomain);
            }
        }
        Ok(())
    }

    /// Stable digest of the signed policy document.
    pub fn policy_digest(&self) -> String {
        let bytes = crate::canonical::canonical_json(&self.policy).unwrap_or_default();
        let digest = Sha256::digest(&bytes);
        let mut out = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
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
    /// Signed, versioned, expiring platform/tenant policy layer.
    pub platform: Option<SignedPolicyLayer>,
}

impl PolicySet {
    /// Builds a policy set from optional system and local documents.
    pub fn new(system: Option<PolicyDocument>, local: Option<PolicyDocument>) -> Self {
        Self {
            system,
            local,
            platform: None,
        }
    }

    /// Wraps a single document as the local layer.
    pub fn from_document(document: PolicyDocument) -> Self {
        Self {
            system: None,
            local: Some(document),
            platform: None,
        }
    }

    /// Attaches a verified platform policy layer.
    pub fn with_platform(mut self, layer: SignedPolicyLayer) -> Self {
        self.platform = Some(layer);
        self
    }

    /// The attached platform policy layer, when present.
    pub fn platform_layer(&self) -> Option<&SignedPolicyLayer> {
        self.platform.as_ref()
    }

    /// Whether a platform policy layer is attached.
    pub fn has_platform(&self) -> bool {
        self.platform.is_some()
    }

    /// Whether no policy layer is configured.
    pub fn is_empty(&self) -> bool {
        self.system.is_none() && self.local.is_none() && self.platform.is_none()
    }

    /// Whether a mandatory system policy is present.
    pub fn has_system(&self) -> bool {
        self.system.is_some()
    }

    /// Whether any loaded document uses policy version 2 (or later).
    pub fn has_v2_document(&self) -> bool {
        self.documents().any(|document| document.version >= 2)
    }

    /// Whether any version-2 rule restricts `capability` for `actor` through
    /// `surfaces` or `option_paths` dimensions.
    ///
    /// Apply-side checks use this to fail closed when a restricted rule
    /// applies to an operation that has no configuration subject.
    pub fn config_subject_required(&self, actor: &Actor, capability: &str) -> bool {
        self.documents()
            .filter(|document| document.version >= 2)
            .flat_map(|document| document.rules.iter())
            .any(|rule| {
                (!rule.surfaces.is_empty() || !rule.option_paths.is_empty())
                    && rule.actors.iter().any(|pattern| actor.matches(pattern))
                    && rule
                        .capabilities
                        .iter()
                        .any(|pattern| glob_match(pattern, capability))
            })
    }

    /// Documents in evaluation order (system, local, platform).
    pub fn documents(&self) -> impl Iterator<Item = &PolicyDocument> {
        self.system
            .iter()
            .chain(self.local.iter())
            .chain(self.platform.iter().map(|layer| &layer.policy))
    }

    /// Approver patterns from the highest-precedence document.
    pub fn approvers(&self) -> &[String] {
        if let Some(system) = &self.system {
            &system.approvers
        } else if let Some(local) = &self.local {
            &local.approvers
        } else if let Some(platform) = &self.platform {
            &platform.policy.approvers
        } else {
            &[]
        }
    }

    /// Whether `principal` matches an approver pattern in the active policy.
    ///
    /// A mandatory system policy remains authoritative; without one, local
    /// and platform-layer approver patterns both apply to remote/platform
    /// approval assertions.
    pub fn principal_is_approver(&self, principal: &Principal) -> bool {
        if let Some(system) = &self.system {
            return principal.matches_any(&system.approvers);
        }
        let mut approvers: Vec<&String> = Vec::new();
        if let Some(local) = &self.local {
            approvers.extend(local.approvers.iter());
        }
        if let Some(platform) = &self.platform {
            approvers.extend(platform.policy.approvers.iter());
        }
        approvers
            .iter()
            .any(|pattern| principal.matches_pattern(pattern))
    }

    /// Evaluates a remote/platform/peer principal under the normal conjunction.
    pub fn evaluate_principal(
        &self,
        principal: &Principal,
        capability: &str,
        hosts: &[PolicyHost],
        now: Timestamp,
    ) -> PolicyDecision {
        self.evaluate_principal_candidates(principal, &[capability], hosts, now)
    }

    /// Evaluates alternative capability aliases for one remote/platform/peer
    /// principal under the normal conjunction.
    pub fn evaluate_principal_candidates(
        &self,
        principal: &Principal,
        capabilities: &[&str],
        hosts: &[PolicyHost],
        now: Timestamp,
    ) -> PolicyDecision {
        self.evaluate_principal_candidates_with_config(principal, capabilities, hosts, None, now)
    }

    /// Evaluates a principal with an optional Policy v2 config subject.
    pub fn evaluate_principal_candidates_with_config(
        &self,
        principal: &Principal,
        capabilities: &[&str],
        hosts: &[PolicyHost],
        config: Option<&ConfigPolicySubject>,
        now: Timestamp,
    ) -> PolicyDecision {
        let subject = PolicySubject::Principal(principal);
        self.evaluate_candidates(&subject, capabilities, hosts, now, true, false, config)
    }

    /// Evaluates a remote/platform/peer principal ignoring host scope.
    pub fn evaluate_principal_unscoped(
        &self,
        principal: &Principal,
        capability: &str,
        now: Timestamp,
    ) -> PolicyDecision {
        let subject = PolicySubject::Principal(principal);
        self.evaluate_candidates(&subject, &[capability], &[], now, false, false, None)
    }

    /// Evaluates peer/platform access requiring an explicit matching grant.
    ///
    /// Default allow/deny documents never grant peer access by themselves:
    /// at least one document must contain a matching allow/require-approval
    /// rule, and every document with a matching rule must permit the request.
    pub fn evaluate_peer(
        &self,
        principal: &Principal,
        capability: &str,
        hosts: &[PolicyHost],
        now: Timestamp,
    ) -> PolicyDecision {
        self.evaluate_peer_candidates(principal, &[capability], hosts, now)
    }

    /// Evaluates alternative capability aliases for peer/platform access,
    /// requiring at least one explicit matching grant across the aliases.
    pub fn evaluate_peer_candidates(
        &self,
        principal: &Principal,
        capabilities: &[&str],
        hosts: &[PolicyHost],
        now: Timestamp,
    ) -> PolicyDecision {
        self.evaluate_peer_candidates_with_config(principal, capabilities, hosts, None, now)
    }

    /// Evaluates peer/platform access with an optional Policy v2 config subject.
    pub fn evaluate_peer_candidates_with_config(
        &self,
        principal: &Principal,
        capabilities: &[&str],
        hosts: &[PolicyHost],
        config: Option<&ConfigPolicySubject>,
        now: Timestamp,
    ) -> PolicyDecision {
        let subject = PolicySubject::Principal(principal);
        self.evaluate_candidates(&subject, capabilities, hosts, now, true, true, config)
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
            config: None,
        };
        self.evaluate_with_scope(&request, false)
    }

    fn evaluate_with_scope(&self, request: &PolicyRequest, check_scope: bool) -> PolicyDecision {
        let subject = PolicySubject::Actor(&request.actor);
        self.evaluate_candidates(
            &subject,
            &[request.capability.as_str()],
            &request.hosts,
            request.now,
            check_scope,
            false,
            request.config.as_ref(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_candidates(
        &self,
        subject: &PolicySubject<'_>,
        capabilities: &[&str],
        hosts: &[PolicyHost],
        now: Timestamp,
        check_scope: bool,
        explicit_only: bool,
        config: Option<&ConfigPolicySubject>,
    ) -> PolicyDecision {
        if let Some(platform) = &self.platform {
            if now < platform.issued_at
                && (platform.issued_at - now).num_seconds() > MAX_CLOCK_SKEW_SECS
            {
                return PolicyDecision::Deny {
                    code: "policy.platform_invalid".to_string(),
                    reason: "platform policy is not valid yet".to_string(),
                    retry_at: None,
                };
            }
            if now >= platform.expires_at {
                return PolicyDecision::Deny {
                    code: "policy.platform_expired".to_string(),
                    reason: "platform policy has expired".to_string(),
                    retry_at: None,
                };
            }
        }

        let capabilities: Vec<&str> = capabilities
            .iter()
            .copied()
            .filter(|capability| !capability.is_empty())
            .collect();
        if capabilities.is_empty() {
            return PolicyDecision::Deny {
                code: "policy.denied".to_string(),
                reason: "policy evaluation requires a capability".to_string(),
                retry_at: None,
            };
        }

        let mut constraints = PolicyConstraints::default();
        let mut requires_approval = false;
        let mut explicit_grant = false;
        let mut closed_windows: Vec<Option<Timestamp>> = Vec::new();
        let mut first_window_reason: Option<String> = None;

        for document in self.documents() {
            let mut matched_document = false;
            for capability in &capabilities {
                let (decision, matched) = document.evaluate_subject_with_scope(
                    subject,
                    capability,
                    hosts,
                    now,
                    check_scope,
                    config,
                );
                if !matched {
                    continue;
                }
                matched_document = true;
                match decision {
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
            if !matched_document {
                match document.default {
                    PolicyEffect::Allow => {}
                    PolicyEffect::Deny => {
                        return PolicyDecision::Deny {
                            code: "policy.denied".to_string(),
                            reason: if explicit_only {
                                "peer access denied by policy default".to_string()
                            } else {
                                "operation denied by policy (default)".to_string()
                            },
                            retry_at: None,
                        };
                    }
                    PolicyEffect::RequireApproval => {
                        if explicit_only {
                            return PolicyDecision::Deny {
                                code: "policy.denied".to_string(),
                                reason: "peer access denied by policy default".to_string(),
                                retry_at: None,
                            };
                        }
                        requires_approval = true;
                    }
                }
            } else if explicit_only {
                explicit_grant = true;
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

        if explicit_only && !explicit_grant {
            return PolicyDecision::Deny {
                code: "policy.denied".to_string(),
                reason: "peer access requires an explicit policy grant".to_string(),
                retry_at: None,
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

/// One change in an integration plan digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationChangeDigest {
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

/// Digest input for `integration_apply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationPlanDigest {
    /// Integration name.
    pub integration: String,
    /// Planned changes, sorted deterministically.
    pub changes: Vec<IntegrationChangeDigest>,
}

impl IntegrationPlanDigest {
    /// Builds a digest from planned changes.
    pub fn from_changes(integration: impl Into<String>, changes: &[Change]) -> Self {
        let mut digest_changes: Vec<IntegrationChangeDigest> = changes
            .iter()
            .map(|change| IntegrationChangeDigest {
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
            integration: integration.into(),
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
    use crate::time::from_unix_secs;
    use chrono::TimeZone;

    fn policy(raw: &str) -> PolicyDocument {
        PolicyDocument::from_toml_str(raw).unwrap()
    }

    fn host(name: &str, tags: &[&str], role: &str) -> PolicyHost {
        PolicyHost {
            name: name.to_string(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            roles: vec![role.to_string()],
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
            config: None,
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

        let decision = doc.evaluate(&request(ops, "integration_apply", vec![]));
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
            doc.evaluate(&request(
                actor(1001, "eve", &[]),
                "integration_apply",
                vec![]
            )),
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

            config: None,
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

            config: None,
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
        assert!(PolicyDocument::from_toml_str("version = 2").is_ok());
        assert!(PolicyDocument::from_toml_str("version = 99").is_err());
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
            resource: crate::provider::DesiredResource {
                kind: "dns.record".into(),
                id: "one".into(),
                attributes: serde_json::json!({"value": "a"}),
            },
            expected: None,
        };
        let mut changed = change.clone();
        changed.resource.attributes = serde_json::json!({"value": "b"});
        let first = IntegrationPlanDigest::from_changes("cloudflare", &[change]);
        let second = IntegrationPlanDigest::from_changes("cloudflare", &[changed]);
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

            config: None,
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

                config: None,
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
            "[[rules]]\nid = \"provider-rollback-plan\"\nactors = [\"*\"]\ncapabilities = [\"integration_rollback\"]\neffect = \"allow\"\nrequire_plan = true\n",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("integration_rollback"),
            "{error}"
        );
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

            config: None,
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
    #[test]
    fn peer_access_requires_explicit_grant_and_principal_patterns_match() {
        let peer = Principal::node(
            NodeKeypair::from_secret_bytes([71; 32]).node_id(),
            Some("acme".into()),
        );
        let platform = Principal::platform("acme", "alice", vec!["operator".into()]);
        assert!(peer.matches_pattern(&format!("node:{}", peer.id)));
        assert!(peer.matches_pattern("node:*"));
        assert!(!peer.matches_pattern("platform:acme/*"));
        assert!(platform.matches_pattern("platform:acme/alice"));
        assert!(platform.matches_pattern("platform:acme/*"));
        assert!(platform.matches_pattern("role:operator"));
        assert!(!platform.matches_pattern("platform:other/*"));

        let default_allow = PolicySet::from_document(policy("version = 1\ndefault = \"allow\"\n"));
        let decision = default_allow.evaluate_peer(&peer, "exec.probe", &[], from_unix_secs(1));
        assert!(
            matches!(decision, PolicyDecision::Deny { ref code, .. } if code == "policy.denied")
        );

        let grant = policy(
            r#"
version = 1
default = "deny"
[[rules]]
id = "peer-grant"
actors = ["node:*"]
capabilities = ["exec.probe"]
effect = "allow"
"#,
        );
        let set = PolicySet::new(Some(default_allow.local.clone().unwrap()), Some(grant));
        // System default allow does not grant peer access, but the local explicit grant does.
        assert!(matches!(
            set.evaluate_peer(&peer, "exec.probe", &[], from_unix_secs(1)),
            PolicyDecision::Allow { .. }
        ));
        let system_deny =
            PolicyDocument::from_toml_str("version = 1\ndefault = \"deny\"\n").unwrap();
        let set = PolicySet::new(
            Some(system_deny),
            Some(policy(
                "version = 1\ndefault = \"allow\"\n[[rules]]\nid = \"peer-grant\"\nactors = [\"node:*\"]\ncapabilities = [\"exec.probe\"]\neffect = \"allow\"\n",
            )),
        );
        // Strict conjunction: a system default deny still denies peer access.
        assert!(matches!(
            set.evaluate_peer(&peer, "exec.probe", &[], from_unix_secs(1)),
            PolicyDecision::Deny { .. }
        ));
        let set = PolicySet::from_document(policy(
            r#"
version = 1
default = "deny"
[[rules]]
id = "peer-grant"
actors = ["node:*"]
capabilities = ["exec.probe"]
effect = "allow"
"#,
        ));
        assert!(matches!(
            set.evaluate_peer(&peer, "exec.probe", &[], from_unix_secs(1)),
            PolicyDecision::Allow { .. }
        ));
        // Candidate aliases allow a grant on the catalog capability.
        let mapped = PolicySet::from_document(policy(
            r#"
version = 1
default = "deny"
[[rules]]
id = "mapped"
actors = ["platform:acme/*"]
capabilities = ["deploy_apply"]
effect = "require_approval"
"#,
        ));
        let decision = mapped.evaluate_peer_candidates(
            &platform,
            &["exec.activate", "deploy_apply"],
            &[],
            from_unix_secs(1),
        );
        assert!(matches!(decision, PolicyDecision::RequireApproval { .. }));
    }

    #[test]
    fn platform_policy_layer_is_signed_versioned_expiring_and_conjunctive() {
        let key = NodeKeypair::from_secret_bytes([72; 32]);
        let anchors = TrustAnchors::new([key.node_id()]);
        let local = PolicyDocument::from_toml_str(
            "version = 1\ndefault = \"allow\"\n[[rules]]\nid = \"local-allow\"\nactors = [\"user:alice\"]\ncapabilities = [\"deploy_apply\"]\neffect = \"allow\"\n",
        )
        .unwrap();
        let platform_doc = PolicyDocument::from_toml_str(
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"platform-allow\"\nactors = [\"user:alice\"]\ncapabilities = [\"deploy_apply\"]\neffect = \"allow\"\n",
        )
        .unwrap();
        let mut layer = SignedPolicyLayer {
            version: 1,
            policy: platform_doc,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: crate::identity::Nonce::from_bytes([3; 32]),
            signer: key.node_id(),
            signature: crate::identity::Signature::from_bytes([0; 64]),
        };
        layer.sign(&key).unwrap();
        layer
            .verify(
                &anchors,
                Some("acme"),
                Some("default"),
                from_unix_secs(1_700_000_010),
            )
            .unwrap();
        assert!(matches!(
            layer.verify(
                &anchors,
                Some("other"),
                Some("default"),
                from_unix_secs(1_700_000_010)
            ),
            Err(TrustError::WrongTenant)
        ));
        assert!(matches!(
            layer.verify(
                &anchors,
                Some("acme"),
                Some("default"),
                from_unix_secs(1_700_000_600)
            ),
            Err(TrustError::Expired)
        ));
        let set = PolicySet::new(None, Some(local)).with_platform(layer.clone());
        let alice = actor(1000, "alice", &[]);
        assert!(matches!(
            set.evaluate(&PolicyRequest {
                actor: alice.clone(),
                capability: "deploy_apply".into(),
                hosts: vec![],
                now: from_unix_secs(1_700_000_010),

                config: None,
            }),
            PolicyDecision::Allow { .. }
        ));
        let expired = set.evaluate(&PolicyRequest {
            actor: alice.clone(),
            capability: "deploy_apply".into(),
            hosts: vec![],
            now: from_unix_secs(1_700_000_600),

            config: None,
        });
        assert!(
            matches!(expired, PolicyDecision::Deny { ref code, .. } if code == "policy.platform_expired")
        );
        let not_yet = set.evaluate(&PolicyRequest {
            actor: alice,
            capability: "deploy_apply".into(),
            hosts: vec![],
            now: from_unix_secs(1_699_999_000),

            config: None,
        });
        assert!(
            matches!(not_yet, PolicyDecision::Deny { ref code, .. } if code == "policy.platform_invalid")
        );
    }

    fn subject(surface: &str, systems: Vec<PolicyHost>, paths: &[&[&str]]) -> ConfigPolicySubject {
        let paths: BTreeSet<OptionPath> = paths
            .iter()
            .map(|segments| {
                OptionPath::from_validated(segments.iter().map(|s| s.to_string()).collect())
            })
            .collect();
        ConfigPolicySubject::new(surface, systems, paths).unwrap()
    }

    fn config_request(capability: &str, subject: Option<ConfigPolicySubject>) -> PolicyRequest {
        PolicyRequest {
            actor: actor(1000, "alice", &[]),
            capability: capability.to_string(),
            hosts: vec![],
            now: from_unix_secs(1_700_000_000),
            config: subject,
        }
    }

    #[test]
    fn v2_validation_requires_version_two_and_rejects_bad_lists_and_patterns() {
        let v1_surface = PolicyDocument::from_toml_str(
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nsurfaces = [\"nixos\"]\n",
        )
        .unwrap_err();
        assert!(v1_surface.to_string().contains("requires policy version 2"));
        let v1_path = PolicyDocument::from_toml_str(
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"boot.*\"]\n",
        )
        .unwrap_err();
        assert!(v1_path.to_string().contains("requires policy version 2"));

        for body in [
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nsurfaces = []\n",
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = []\n",
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"sync_apply\"]\neffect = \"allow\"\nsurfaces = [\"nixos\"]\n",
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"boot.**\"]\n",
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\nsurfaces = [\"x\"]\nsurfaces = [\"x\"]\n",
        ] {
            assert!(
                PolicyDocument::from_toml_str(body).is_err(),
                "policy should fail: {body}"
            );
        }

        let too_many = (0..=MAX_POLICY_PATTERNS_PER_RULE)
            .map(|index| format!("\"s{index}.*\""))
            .collect::<Vec<_>>()
            .join(", ");
        let body = format!(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [{too_many}]\n"
        );
        assert!(PolicyDocument::from_toml_str(&body).is_err());

        let long_pattern = format!("a{}", "b".repeat(256));
        let body = format!(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"{long_pattern}\"]\n"
        );
        assert!(PolicyDocument::from_toml_str(&body).is_err());

        let deep = (0..=32)
            .map(|index| format!("s{index}"))
            .collect::<Vec<_>>()
            .join(".");
        let body = format!(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"{deep}\"]\n"
        );
        assert!(PolicyDocument::from_toml_str(&body).is_err());

        let long_surface = "x".repeat(65);
        let body = format!(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nsurfaces = [\"{long_surface}\"]\n"
        );
        assert!(PolicyDocument::from_toml_str(&body).is_err());

        for capability in CONFIG_SUBJECT_CAPABILITIES {
            let body = format!(
                "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"{capability}\"]\neffect = \"allow\"\nsurfaces = [\"nixos\"]\noption_paths = [\"services.nginx.*\"]\n"
            );
            let doc = PolicyDocument::from_toml_str(&body).unwrap();
            assert_eq!(doc.version, 2);
        }
        let wildcard = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_*\"]\neffect = \"allow\"\noption_paths = [\"boot.*\"]\n",
        )
        .unwrap();
        assert_eq!(wildcard.rules[0].option_paths, vec!["boot.*".to_string()]);
    }

    #[test]
    fn v1_documents_ignore_config_and_v2_without_fields_decides_like_v1() {
        for version in [1, 2] {
            let doc = PolicyDocument::from_toml_str(&format!(
                "version = {version}\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nscope = {{ hosts = [\"web-*\"] }}\nmax_hosts = 1\n"
            ))
            .unwrap();
            let web = host("web-1", &["edge"], "server");
            let cfg = subject("nixos", vec![web.clone()], &[&["boot", "loader", "enable"]]);

            // Config operations are hostless; without a subject a restricted
            // scope never matches an empty host set.
            let without_config = doc.evaluate(&PolicyRequest {
                actor: actor(1000, "alice", &[]),
                capability: "config_propose".into(),
                hosts: vec![],
                now: from_unix_secs(1_700_000_000),
                config: None,
            });
            let with_config = doc.evaluate(&config_request("config_propose", Some(cfg.clone())));
            if version == 1 {
                // Policy v1 ignores `config`; request hosts are empty so the
                // restricted scope never matches.
                let v1_with_config = doc.evaluate(&PolicyRequest {
                    actor: actor(1000, "alice", &[]),
                    capability: "config_propose".into(),
                    hosts: vec![],
                    now: from_unix_secs(1_700_000_000),
                    config: Some(cfg.clone()),
                });
                assert!(matches!(
                    v1_with_config,
                    PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
                ));
                assert_eq!(v1_with_config, without_config);
            } else {
                // v2 with a subject uses subject systems for scope and counts.
                assert!(matches!(with_config, PolicyDecision::Allow { .. }));
                assert!(matches!(
                    without_config,
                    PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
                ));
            }
        }

        // Property-style loop: v1 decisions are identical with and without a
        // config subject for every combination.
        let actors = [actor(1000, "alice", &["ops"]), actor(1001, "bob", &["dev"])];
        let capabilities = ["config_propose", "config_commit", "deploy_apply", "other"];
        let path_sets: [&[&[&str]]; 3] = [
            &[],
            &[&["boot", "loader", "enable"]],
            &[
                &["services", "nginx", "enable"],
                &["boot", "loader", "enable"],
            ],
        ];
        let system_sets = [
            vec![],
            vec![host("web-1", &["edge"], "server")],
            vec![
                host("web-1", &["edge"], "server"),
                host("db-1", &["core"], "database"),
            ],
        ];
        let snippets = [
            "version = 1\ndefault = \"deny\"\n",
            "version = 1\ndefault = \"allow\"\n",
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"a\"\nactors = [\"*\"]\ncapabilities = [\"config_*\"]\neffect = \"allow\"\n",
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"s\"\nactors = [\"user:alice\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nscope = { tags = [\"edge\"] }\n",
            "version = 1\ndefault = \"allow\"\n[[rules]]\nid = \"m\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\nmax_hosts = 1\n",
        ];
        for snippet in snippets {
            let doc = PolicyDocument::from_toml_str(snippet).unwrap();
            for actor in &actors {
                for capability in capabilities {
                    for paths in path_sets {
                        for systems in &system_sets {
                            let cfg = subject("nixos", systems.clone(), paths);
                            let now = from_unix_secs(1_700_000_000);
                            let base = PolicyRequest {
                                actor: actor.clone(),
                                capability: capability.into(),
                                hosts: systems.clone(),
                                now,
                                config: None,
                            };
                            let with_cfg = PolicyRequest {
                                config: Some(cfg),
                                ..base.clone()
                            };
                            assert_eq!(
                                doc.evaluate(&base),
                                doc.evaluate(&with_cfg),
                                "v1 doc {snippet} actor {actor:?} cap {capability}"
                            );
                        }
                    }
                }
            }
        }

        // Property-style loop: v2 documents without v2 fields decide like v1
        // for hostless/config-less requests.
        for version in [1, 2] {
            let doc = PolicyDocument::from_toml_str(&format!(
                "version = {version}\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nscope = {{ tags = [\"edge\"] }}\n"
            ))
            .unwrap();
            for hosts in [vec![], vec![host("web-1", &["edge"], "server")]] {
                let decision = doc.evaluate(&PolicyRequest {
                    actor: actor(1000, "alice", &[]),
                    capability: "config_propose".into(),
                    hosts: hosts.clone(),
                    now: from_unix_secs(1_700_000_000),
                    config: None,
                });
                let baseline = PolicyDocument::from_toml_str(
                    "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nscope = { tags = [\"edge\"] }\n",
                )
                .unwrap()
                .evaluate(&PolicyRequest {
                    actor: actor(1000, "alice", &[]),
                    capability: "config_propose".into(),
                    hosts,
                    now: from_unix_secs(1_700_000_000),
                    config: None,
                });
                assert_eq!(decision, baseline, "version {version}");
            }
        }
    }

    #[test]
    fn v2_restricted_dimensions_never_match_without_subject() {
        let doc = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"paths\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"boot.*\"]\n",
        )
        .unwrap();
        assert!(matches!(
            doc.evaluate(&config_request("config_propose", None)),
            PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
        ));
        assert!(matches!(
            doc.evaluate(&config_request(
                "config_propose",
                Some(subject("nixos", vec![], &[&["boot", "loader"]])),
            )),
            PolicyDecision::Allow { .. }
        ));

        let surfaces = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"surface\"\nactors = [\"*\"]\ncapabilities = [\"config_freeze\"]\neffect = \"allow\"\nsurfaces = [\"nixos\"]\n",
        )
        .unwrap();
        assert!(matches!(
            surfaces.evaluate(&config_request("config_freeze", None)),
            PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
        ));
        assert!(matches!(
            surfaces.evaluate(&config_request(
                "config_freeze",
                Some(subject("nixos", vec![], &[])),
            )),
            PolicyDecision::Allow { .. }
        ));
        assert!(matches!(
            surfaces.evaluate(&config_request(
                "config_freeze",
                Some(subject("home-manager", vec![], &[])),
            )),
            PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
        ));
    }

    #[test]
    fn v2_effect_dependent_path_matching_allow_every_and_deny_any() {
        let allow_doc = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"nginx-only\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"services.nginx.*\"]\n",
        )
        .unwrap();
        let nginx = subject(
            "nixos",
            vec![host("web-1", &["edge"], "server")],
            &[&["services", "nginx", "enable"]],
        );
        assert!(matches!(
            allow_doc.evaluate(&config_request("config_propose", Some(nginx))),
            PolicyDecision::Allow { .. }
        ));
        let mixed = subject(
            "nixos",
            vec![host("web-1", &["edge"], "server")],
            &[
                &["boot", "loader", "enable"],
                &["services", "nginx", "enable"],
            ],
        );
        assert!(matches!(
            allow_doc.evaluate(&config_request("config_propose", Some(mixed.clone()))),
            PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
        ));
        let empty_paths = subject("nixos", vec![host("web-1", &["edge"], "server")], &[]);
        assert!(matches!(
            allow_doc.evaluate(&config_request("config_propose", Some(empty_paths))),
            PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
        ));

        // A require_approval boot rule cannot be bypassed by adding a harmless
        // path: any overlapping path matches the rule.
        let gate_doc = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"boot-gate\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"require_approval\"\noption_paths = [\"boot.*\"]\n",
        )
        .unwrap();
        let boot_only = subject("nixos", vec![], &[&["boot", "loader", "enable"]]);
        assert!(matches!(
            gate_doc.evaluate(&config_request("config_propose", Some(boot_only))),
            PolicyDecision::RequireApproval { .. }
        ));
        assert!(matches!(
            gate_doc.evaluate(&config_request("config_propose", Some(mixed.clone()))),
            PolicyDecision::RequireApproval { .. }
        ));
        let nginx_only = subject("nixos", vec![], &[&["services", "nginx", "enable"]]);
        assert!(matches!(
            gate_doc.evaluate(&config_request("config_propose", Some(nginx_only))),
            PolicyDecision::Allow { .. }
        ));

        // Patterns overlap when either is a prefix of the other.
        let deny_services = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"no-services\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"deny\"\noption_paths = [\"services.nginx\"]\n",
        )
        .unwrap();
        for path in [
            vec!["services", "nginx"],
            vec!["services", "nginx", "enable"],
            vec!["services"],
        ] {
            let subj = subject("nixos", vec![], &[path.as_slice()]);
            assert!(matches!(
                deny_services.evaluate(&config_request("config_propose", Some(subj))),
                PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
            ));
        }
        let unrelated = subject("nixos", vec![], &[&["boot", "loader", "enable"]]);
        assert!(matches!(
            deny_services.evaluate(&config_request("config_propose", Some(unrelated))),
            PolicyDecision::Allow { .. }
        ));
    }

    #[test]
    fn v2_scope_max_hosts_and_conjunction_use_subject_systems() {
        let scoped_deny = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"edge-gate\"\nactors = [\"*\"]\ncapabilities = [\"config_freeze\"]\neffect = \"deny\"\nscope = { tags = [\"edge\"] }\n",
        )
        .unwrap();
        let mixed_systems = subject(
            "nixos",
            vec![
                host("web-1", &["edge"], "server"),
                host("db-1", &["core"], "database"),
            ],
            &[&["boot", "loader"]],
        );
        assert!(matches!(
            scoped_deny.evaluate(&config_request("config_freeze", Some(mixed_systems.clone()))),
            PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
        ));

        let scoped_allow = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"edge-only\"\nactors = [\"*\"]\ncapabilities = [\"config_freeze\"]\neffect = \"allow\"\nscope = { tags = [\"edge\"] }\n",
        )
        .unwrap();
        assert!(matches!(
            scoped_allow.evaluate(&config_request("config_freeze", Some(mixed_systems))),
            PolicyDecision::Deny { ref code, .. } if code == "policy.denied"
        ));
        let edge_only = subject(
            "nixos",
            vec![host("web-1", &["edge"], "server")],
            &[&["boot", "loader"]],
        );
        assert!(matches!(
            scoped_allow.evaluate(&config_request("config_freeze", Some(edge_only))),
            PolicyDecision::Allow { .. }
        ));

        let max_hosts = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"one\"\nactors = [\"*\"]\ncapabilities = [\"config_handover\"]\neffect = \"allow\"\nmax_hosts = 1\n",
        )
        .unwrap();
        let two = subject(
            "nixos",
            vec![
                host("web-1", &["edge"], "server"),
                host("db-1", &["core"], "database"),
            ],
            &[&["boot", "loader"]],
        );
        // Request hosts stay empty; max_hosts must count subject systems.
        assert!(matches!(
            max_hosts.evaluate(&config_request("config_handover", Some(two))),
            PolicyDecision::Deny { ref code, .. } if code == "policy.max_hosts"
        ));
        let one = subject(
            "nixos",
            vec![host("web-1", &["edge"], "server")],
            &[&["boot", "loader"]],
        );
        assert!(matches!(
            max_hosts.evaluate(&config_request("config_handover", Some(one))),
            PolicyDecision::Allow { .. }
        ));

        // System v1 document + local v2 document are a strict conjunction.
        let system = PolicyDocument::from_toml_str(
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"system\"\nactors = [\"user:alice\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\n",
        )
        .unwrap();
        let local = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"local\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"boot.*\"]\n",
        )
        .unwrap();
        let set = PolicySet::new(Some(system), Some(local));
        let good = subject("nixos", vec![], &[&["boot", "loader", "enable"]]);
        let bad = subject("nixos", vec![], &[&["services", "nginx", "enable"]]);
        assert!(matches!(
            set.evaluate(&config_request("config_commit", Some(good))),
            PolicyDecision::Allow { .. }
        ));
        assert!(matches!(
            set.evaluate(&config_request("config_commit", Some(bad))),
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn config_subject_required_matches_restricted_apply_rules() {
        let alice = actor(1000, "alice", &[]);
        let bob = actor(1001, "bob", &[]);
        let restricted = PolicySet::from_document(
            PolicyDocument::from_toml_str(
                "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"apply-paths\"\nactors = [\"user:alice\"]\ncapabilities = [\"deploy_apply\"]\neffect = \"require_approval\"\noption_paths = [\"boot.*\"]\n",
            )
            .unwrap(),
        );
        assert!(restricted.config_subject_required(&alice, "deploy_apply"));
        assert!(!restricted.config_subject_required(&alice, "sync_apply"));
        assert!(!restricted.config_subject_required(&bob, "deploy_apply"));

        let wildcard = PolicySet::from_document(
            PolicyDocument::from_toml_str(
                "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"all\"\nactors = [\"*\"]\ncapabilities = [\"*\"]\neffect = \"deny\"\nsurfaces = [\"nixos\"]\n",
            )
            .unwrap(),
        );
        assert!(wildcard.config_subject_required(&alice, "deploy_apply"));
        assert!(wildcard.config_subject_required(&alice, "sync_apply"));

        let combined = PolicySet::from_document(
            PolicyDocument::from_toml_str(
                "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"combined\"\nactors = [\"*\"]\ncapabilities = [\"sync_apply\", \"deploy_apply\"]\neffect = \"allow\"\noption_paths = [\"boot.*\"]\n",
            )
            .unwrap(),
        );
        assert!(combined.config_subject_required(&alice, "sync_apply"));
        assert!(combined.config_subject_required(&alice, "deploy_apply"));

        let unrestricted = PolicySet::from_document(
            PolicyDocument::from_toml_str(
                "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"plain\"\nactors = [\"*\"]\ncapabilities = [\"*\"]\neffect = \"allow\"\n",
            )
            .unwrap(),
        );
        assert!(!unrestricted.config_subject_required(&alice, "deploy_apply"));
        assert!(!unrestricted.config_subject_required(&alice, "sync_apply"));
    }

    #[test]
    fn subject_bounds_refuse_instead_of_truncating() {
        let many_paths: BTreeSet<OptionPath> = (0..=MAX_CONFIG_POLICY_PATHS)
            .map(|index| OptionPath::from_validated(vec![format!("s{index}")]))
            .collect();
        let error = ConfigPolicySubject::new("nixos", vec![], many_paths).unwrap_err();
        assert_eq!(
            match error {
                NodError::ConfigLayer { code, .. } => code,
                other => other.to_string(),
            },
            "config.policy_subject_too_large"
        );
        let many_systems: Vec<PolicyHost> = (0..=MAX_CONFIG_POLICY_SYSTEMS)
            .map(|index| host(&format!("h{index}"), &[], "server"))
            .collect();
        let error = ConfigPolicySubject::new("nixos", many_systems, BTreeSet::new()).unwrap_err();
        assert!(matches!(
            error,
            NodError::ConfigLayer { ref code, .. } if code == "config.policy_subject_too_large"
        ));
    }

    #[test]
    fn v1_signing_bytes_and_policy_digest_golden_are_unchanged() {
        let doc = PolicyDocument::from_toml_str(
            "version = 1\ndefault = \"deny\"\napprovers = [\"user:alice\"]\n[[rules]]\nid = \"allow-deploy\"\nactors = [\"*\"]\ncapabilities = [\"deploy_apply\"]\neffect = \"allow\"\nrequire_plan = true\nmax_hosts = 2\n",
        )
        .unwrap();
        let expected_policy_json = r#"{"approvers":["user:alice"],"default":"deny","rules":[{"actors":["*"],"canary_hold_secs":null,"capabilities":["deploy_apply"],"effect":"allow","id":"allow-deploy","max_hosts":2,"require_canary_healthy":false,"require_plan":true,"scope":null,"windows":[]}],"version":1}"#;
        assert_eq!(
            crate::canonical::canonical_json(&doc).unwrap(),
            expected_policy_json.as_bytes()
        );
        let key = NodeKeypair::from_secret_bytes([7; 32]);
        let layer = SignedPolicyLayer {
            version: 1,
            policy: doc,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([3; 32]),
            signer: key.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        let expected_signing = format!(
            r#"{{"expires_at":"2023-11-14T22:23:20Z","issued_at":"2023-11-14T22:13:20Z","nonce":"{}","policy":{},"signer":"{}","tenant":"acme","trust_domain":"default","version":1}}"#,
            "03".repeat(32),
            expected_policy_json,
            key.node_id().to_hex()
        );
        assert_eq!(layer.signing_bytes().unwrap(), expected_signing.as_bytes());
        assert_eq!(
            layer.policy_digest(),
            "dbdc38134e4297a91adb68eb879fc56e0a0c2f29ab0dc0221ee35c3a030d5a52"
        );
        // v2 fields are skipped when empty and present when set.
        let v2 = PolicyDocument::from_toml_str(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"r\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nsurfaces = [\"nixos\"]\noption_paths = [\"boot.*\"]\n",
        )
        .unwrap();
        let value = serde_json::to_value(&v2).unwrap();
        assert_eq!(value["rules"][0]["surfaces"], serde_json::json!(["nixos"]));
        assert_eq!(
            value["rules"][0]["option_paths"],
            serde_json::json!(["boot.*"])
        );
        let roundtrip: PolicyDocument = serde_json::from_value(value).unwrap();
        assert_eq!(roundtrip, v2);
    }
}
