//! Post-activation health verdicts (ADR-029).
//!
//! Two observations, one decision. A snapshot is what the probes saw at one
//! moment; a verdict is what a deployment concludes by comparing the snapshot
//! it took before activating with the one it took after.
//!
//! The rules live here, in the domain, because they are policy and not I/O:
//! `probe` turns command output into a snapshot, the deployers run the
//! commands, and this module decides what the difference means.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::HealthCheckConfig;

/// Schema identifier of `/etc/nod/health.json` (`nod-health/v1`, ADR-098).
pub const HEALTH_CONTRACT_SCHEMA: &str = "nod-health/v1";

/// Device-local health contract written into a NixOS closure at
/// `/etc/nod/health.json` (ADR-098).
///
/// This is a strict mirror of the generated file: unknown fields and an
/// unsupported schema are rejected instead of silently falling back to
/// defaults. A missing file keeps the existing default checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HealthContract {
    /// Schema identifier, must be [`HEALTH_CONTRACT_SCHEMA`].
    pub schema: String,
    /// Same camelCase health values as `options.nod.healthChecks`.
    pub health_checks: HealthCheckConfig,
    /// Problem label (exact or prefix) → setting name for readable findings.
    #[serde(default)]
    pub origins: BTreeMap<String, String>,
}

impl HealthContract {
    /// Validates the schema identifier and origin entries.
    pub fn validate(&self) -> Result<(), crate::errors::NodError> {
        if self.schema != HEALTH_CONTRACT_SCHEMA {
            return Err(crate::errors::NodError::config(format!(
                "unsupported health contract schema `{}` (expected `{HEALTH_CONTRACT_SCHEMA}`)",
                self.schema
            )));
        }
        for (problem, setting) in &self.origins {
            if problem.trim().is_empty() || setting.trim() != setting || setting.is_empty() {
                return Err(crate::errors::NodError::config(
                    "health contract origins must map non-empty problem labels to non-empty setting names",
                ));
            }
        }
        Ok(())
    }

    /// Returns the contract as a host health configuration with origins merged
    /// into the `origins` field.
    pub fn into_health_config(self) -> HealthCheckConfig {
        let mut checks = self.health_checks;
        checks.origins = self.origins;
        checks
    }
}

/// One readable health finding derived from a raw problem label and origins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HealthFinding {
    /// Raw problem label from the probe/verdict (kept for detail).
    pub problem: String,
    /// Setting path that caused the problem, when the origin map names one.
    #[serde(default)]
    pub setting: Option<String>,
    /// Human-readable summary naming the setting when known.
    pub summary: String,
}

/// Finds the setting for `problem` using exact, unit-normalized and
/// longest-prefix matching against `origins`.
pub fn origin_for_problem<'a>(
    problem: &str,
    origins: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    if let Some(setting) = origins.get(problem) {
        return Some(setting.as_str());
    }
    if let Some(rest) = problem.strip_prefix("unit ") {
        if let Some((unit, _)) = rest.split_once(':') {
            if let Some(setting) = origins.get(unit.trim()) {
                return Some(setting.as_str());
            }
        }
    }
    let mut best: Option<(&str, &str)> = None;
    for (label, setting) in origins {
        if let Some(rest) = problem.strip_prefix(label.as_str()) {
            let boundary = rest.is_empty()
                || rest.starts_with(':')
                || rest.starts_with(' ')
                || rest.starts_with('.');
            if boundary && best.is_none_or(|(current, _)| label.len() > current.len()) {
                best = Some((label.as_str(), setting.as_str()));
            }
        }
    }
    best.map(|(_, setting)| setting)
}

/// Builds a readable finding for one raw problem label.
pub fn finding_for_problem(problem: &str, origins: &BTreeMap<String, String>) -> HealthFinding {
    let setting = origin_for_problem(problem, origins).map(str::to_string);
    let summary = match &setting {
        Some(setting) => {
            let trimmed = problem.trim();
            let unit_like = trimmed.ends_with(".service") || trimmed.starts_with("unit ");
            if trimmed.starts_with("http ") {
                format!("`{problem}` from setting `{setting}` failed the readiness check")
            } else if trimmed.starts_with("tcp port ") {
                format!("`{problem}` from setting `{setting}` is not listening")
            } else if unit_like && trimmed.contains("failed") {
                format!("`{problem}` from setting `{setting}` failed")
            } else if unit_like {
                format!("`{problem}` from setting `{setting}` keeps restarting")
            } else {
                format!("`{problem}` from setting `{setting}` is unhealthy")
            }
        }
        None => problem.to_string(),
    };
    HealthFinding {
        problem: problem.to_string(),
        setting,
        summary,
    }
}

/// Builds findings for every problem named by `verdict`, bounded to the
/// verdict's own problem list (Healthy/PendingReboot/Unverified have none).
pub fn findings_for_verdict(
    verdict: &HealthVerdict,
    origins: &BTreeMap<String, String>,
) -> Vec<HealthFinding> {
    verdict
        .problems()
        .iter()
        .map(|problem| finding_for_problem(problem, origins))
        .collect()
}

/// Builds a comparison baseline for a settled assertion: the pre-activation
/// problems stay, while restart counters for units the switch touched come
/// from the sample taken right after the switch (ADR-098).
pub fn baseline_with_post_switch_counters(
    pre_baseline: Option<&HealthSnapshot>,
    post_switch: &HealthSnapshot,
    touched: &[String],
) -> HealthSnapshot {
    let mut baseline = pre_baseline.cloned().unwrap_or_default();
    for unit in touched {
        if let Some(count) = post_switch.counters.get(unit).copied() {
            baseline.counters.insert(unit.clone(), count);
        }
    }
    baseline
}

/// Whether a required unit is reported failed in `snapshot`.
pub fn required_unit_failed(snapshot: &HealthSnapshot, required_units: &[String]) -> bool {
    snapshot.problems.iter().any(|problem| {
        required_units.iter().any(|unit| {
            problem == unit
                || (problem.starts_with(&format!("unit {unit}:"))
                    && problem.to_ascii_lowercase().contains("fail"))
        })
    })
}

/// Whether any observed restart counter rose beyond the allowance relative to
/// `baseline`.
pub fn restart_counter_rose(
    baseline: &HealthSnapshot,
    current: &HealthSnapshot,
    allowed_increase: u32,
) -> bool {
    current.counters.iter().any(|(item, count)| {
        let before = baseline.counters.get(item).copied().unwrap_or(0);
        *count > before.saturating_add(allowed_increase)
    })
}

/// Early-failure predicate for a settle sample (ADR-098): a required unit
/// failed or a tracked restart counter rose beyond the allowance.
pub fn settle_early_failure(
    baseline: &HealthSnapshot,
    current: &HealthSnapshot,
    allowed_increase: u32,
    required_units: &[String],
) -> bool {
    required_unit_failed(current, required_units)
        || restart_counter_rose(baseline, current, allowed_increase)
}

/// Pure settle-window verdict: samples are judged in order; the first sample
/// that trips the early-failure predicate decides the verdict, otherwise the
/// final sample is judged against the baseline. An empty sample list judges
/// the baseline itself.
pub fn settle_verdict(
    baseline: &HealthSnapshot,
    samples: &[HealthSnapshot],
    allowed_increase: u32,
    required_units: &[String],
) -> HealthVerdict {
    if samples.is_empty() {
        return verdict_against(Some(baseline), baseline, allowed_increase);
    }
    for sample in samples {
        if settle_early_failure(baseline, sample, allowed_increase, required_units) {
            return verdict_against(Some(baseline), sample, allowed_increase);
        }
    }
    verdict_against(
        Some(baseline),
        samples.last().expect("samples is non-empty"),
        allowed_increase,
    )
}

/// What the health probes observed at one moment.
///
/// The snapshot is intentionally probe-agnostic: probes report problem labels
/// and optional monotonic counters, and the domain compares snapshots without
/// knowing whether the labels name systemd units, containers, HTTP checks or
/// anything else.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HealthSnapshot {
    /// Problems reported by probes (failed units/services, failed checks, ...).
    #[serde(default)]
    pub problems: Vec<String>,
    /// Monotonic counters reported by probes, keyed by observed item.
    ///
    /// A counter that grows quickly can still look clean at the sample; the
    /// counter is the only evidence of a loop. Compared against the baseline.
    #[serde(default)]
    pub counters: std::collections::BTreeMap<String, u32>,
}

impl HealthSnapshot {
    /// A snapshot with no problems at all.
    pub fn clean() -> Self {
        Self::default()
    }

    /// Every problem, deduplicated and ordered.
    pub fn sorted_problems(&self) -> Vec<String> {
        let mut problems = self.problems.clone();
        problems.sort();
        problems.dedup();
        problems
    }

    /// Whether this snapshot shows no problem at all.
    pub fn is_clean(&self) -> bool {
        self.sorted_problems().is_empty()
    }
}

/// What a deployment concludes about one host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "verdict", rename_all = "kebab-case")]
pub enum HealthVerdict {
    /// Every problem the snapshot shows is new, and there are none.
    Healthy,
    /// At least one problem appeared that the baseline did not have. This is
    /// the deployment's own damage and the only verdict that may roll back.
    Degraded {
        /// Problems that regressed, ordered.
        problems: Vec<String>,
    },
    /// Problems exist, but every one of them was already there before the
    /// activation. Reported, never punished.
    DegradedPreExisting {
        /// Problems that were already degraded, ordered.
        problems: Vec<String>,
    },
    /// The deployment could not be observed: checks are disabled, or the probe
    /// itself failed. Never reported as healthy, never rolled back.
    Unverified {
        /// Why no observation was possible.
        reason: String,
    },
    /// The new configuration needs a reboot before it takes effect.
    PendingReboot,
}

impl HealthVerdict {
    /// Stable kebab-case verdict label used in events and metrics.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded { .. } => "degraded",
            Self::DegradedPreExisting { .. } => "degraded-pre-existing",
            Self::Unverified { .. } => "unverified",
            Self::PendingReboot => "pending-reboot",
        }
    }

    /// Whether the deployment caused the degradation.
    ///
    /// `DegradedPreExisting` deliberately does not count: rolling back a
    /// deployment for a fault it did not cause is how a rollout policy loses
    /// its credibility.
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Degraded { .. })
    }

    /// The problems this verdict names, ordered.
    pub fn problems(&self) -> &[String] {
        match self {
            Self::Healthy | Self::PendingReboot | Self::Unverified { .. } => &[],
            Self::Degraded { problems } | Self::DegradedPreExisting { problems } => problems,
        }
    }

    /// Whether the fleet may treat this host as converged.
    ///
    /// Only `Healthy` counts. `PendingReboot` still owes a reboot and
    /// `Unverified` was never observed; calling either converged is the
    /// confusion this taxonomy exists to remove.
    pub fn is_converged(&self) -> bool {
        matches!(self, Self::Healthy)
    }
}

/// What one host's deployment produced, beyond "it did not error".
///
/// Activation errors stay errors; this is the verdict about the state the
/// activation left behind, which the caller needs in order to decide whether to
/// roll back, keep going, or report an unobserved host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentReport {
    /// What verification concluded.
    pub health: HealthVerdict,
}

impl DeploymentReport {
    /// A report that could not observe the host.
    pub fn unverified(reason: impl Into<String>) -> Self {
        Self {
            health: HealthVerdict::Unverified {
                reason: reason.into(),
            },
        }
    }

    /// A report that observed the host and found it healthy.
    pub fn healthy() -> Self {
        Self {
            health: HealthVerdict::Healthy,
        }
    }
}

/// Compares the post-activation observation with the pre-activation baseline.
///
/// The rules, in order:
///
/// 1. Nothing degraded now: `Healthy`, even when the baseline was worse. An
///    improvement is not a reason to complain.
/// 2. No usable baseline: `Degraded`. Not knowing what the host looked like is
///    not evidence that the deployment was harmless.
/// 3. Every current problem was already a problem: `DegradedPreExisting`.
/// 4. Anything else appeared: `Degraded`, naming only the problems that regressed.
pub fn verdict_against(
    baseline: Option<&HealthSnapshot>,
    current: &HealthSnapshot,
    allowed_counter_increase: u32,
) -> HealthVerdict {
    let mut current_problems = current.sorted_problems();

    let mut looping = Vec::new();
    for (item, count) in &current.counters {
        let before = baseline
            .and_then(|baseline| baseline.counters.get(item))
            .copied()
            .unwrap_or(0);
        if *count > before.saturating_add(allowed_counter_increase) {
            looping.push(item.clone());
        }
    }
    for item in looping {
        if !current_problems.contains(&item) {
            current_problems.push(item);
        }
    }
    current_problems.sort();

    if current_problems.is_empty() {
        return HealthVerdict::Healthy;
    }

    let Some(baseline) = baseline else {
        return HealthVerdict::Degraded {
            problems: current_problems,
        };
    };

    let before = baseline.sorted_problems();
    let regressed: Vec<String> = current_problems
        .iter()
        .filter(|item| !before.contains(item))
        .cloned()
        .collect();

    if regressed.is_empty() {
        HealthVerdict::DegradedPreExisting {
            problems: current_problems,
        }
    } else {
        HealthVerdict::Degraded {
            problems: regressed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(failed: &[&str], restarting: &[&str]) -> HealthSnapshot {
        let mut problems: Vec<String> = failed.iter().map(|item| item.to_string()).collect();
        problems.extend(restarting.iter().map(|item| item.to_string()));
        HealthSnapshot {
            problems,
            counters: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn different_probe_kinds_for_the_same_unit_are_one_problem() {
        let snap = snapshot(&["crowdsec.service"], &["crowdsec.service"]);
        assert_eq!(snap.sorted_problems(), vec!["crowdsec.service".to_string()]);
    }

    #[test]
    fn a_clean_host_is_healthy_even_when_it_improved() {
        let baseline = snapshot(&["old.service"], &[]);
        let current = snapshot(&[], &[]);

        assert_eq!(
            verdict_against(Some(&baseline), &current, 0),
            HealthVerdict::Healthy
        );
    }

    #[test]
    fn a_missing_baseline_never_counts_as_healthy() {
        let current = snapshot(&["new.service"], &[]);

        assert_eq!(
            verdict_against(None, &current, 0),
            HealthVerdict::Degraded {
                problems: vec!["new.service".to_string()]
            }
        );
    }

    #[test]
    fn a_preexisting_problem_is_reported_but_not_attributed() {
        let baseline = snapshot(&["old.service"], &[]);
        let current = snapshot(&["old.service"], &[]);

        let verdict = verdict_against(Some(&baseline), &current, 0);
        assert_eq!(
            verdict,
            HealthVerdict::DegradedPreExisting {
                problems: vec!["old.service".to_string()]
            }
        );
        assert!(!verdict.is_failure());
    }

    #[test]
    fn a_regression_names_only_the_units_it_caused() {
        let baseline = snapshot(&["old.service"], &[]);
        let current = snapshot(&["old.service", "new.service"], &["loop.service"]);

        assert_eq!(
            verdict_against(Some(&baseline), &current, 0),
            HealthVerdict::Degraded {
                problems: vec!["loop.service".to_string(), "new.service".to_string()]
            }
        );
    }

    #[test]
    fn a_restart_loop_that_started_after_the_deploy_is_a_failure() {
        let baseline = snapshot(&[], &[]);
        let current = snapshot(&[], &["crowdsec.service"]);

        let verdict = verdict_against(Some(&baseline), &current, 0);
        assert!(verdict.is_failure());
        assert_eq!(verdict.problems(), &["crowdsec.service".to_string()]);
    }

    #[test]
    fn a_preexisting_loop_stops_being_attributed_when_it_recovers_and_returns() {
        // The host was looping before, is clean at the baseline, and loops
        // again after: that is a regression, not history.
        let baseline = snapshot(&[], &[]);
        let current = snapshot(&[], &["crowdsec.service"]);

        assert!(verdict_against(Some(&baseline), &current, 0).is_failure());
    }

    #[test]
    fn an_extra_problem_is_part_of_the_verdict() {
        let baseline = HealthSnapshot::clean();
        let current = HealthSnapshot {
            problems: vec!["unit web.service: inactive (failed)".to_string()],
            ..HealthSnapshot::clean()
        };

        let verdict = verdict_against(Some(&baseline), &current, 0);
        assert!(verdict.is_failure());
        assert_eq!(
            verdict.problems(),
            &["unit web.service: inactive (failed)".to_string()]
        );
    }

    #[test]
    fn a_restart_counter_above_the_allowed_increase_is_a_failure() {
        let mut baseline = snapshot(&[], &[]);
        baseline.counters.insert("web.service".to_string(), 1);
        let mut current = snapshot(&[], &[]);
        current.counters.insert("web.service".to_string(), 2);

        let verdict = verdict_against(Some(&baseline), &current, 0);
        assert!(verdict.is_failure());
        assert_eq!(verdict.problems(), &["web.service".to_string()]);
    }

    #[test]
    fn an_allowed_restart_increase_is_healthy() {
        let mut baseline = snapshot(&[], &[]);
        baseline.counters.insert("web.service".to_string(), 1);
        let mut current = snapshot(&[], &[]);
        current.counters.insert("web.service".to_string(), 2);

        assert_eq!(
            verdict_against(Some(&baseline), &current, 1),
            HealthVerdict::Healthy
        );
    }

    #[test]
    fn an_unchanged_counter_is_not_a_regression() {
        let mut baseline = snapshot(&[], &[]);
        baseline.counters.insert("web.service".to_string(), 5);
        let mut current = snapshot(&[], &[]);
        current.counters.insert("web.service".to_string(), 5);

        assert_eq!(
            verdict_against(Some(&baseline), &current, 0),
            HealthVerdict::Healthy
        );
    }

    #[test]
    fn a_restart_without_baseline_is_degraded() {
        let mut current = snapshot(&[], &[]);
        current.counters.insert("web.service".to_string(), 1);

        assert!(verdict_against(None, &current, 0).is_failure());
    }

    #[test]
    fn health_contract_parses_strictly_and_merges_origins() {
        let contract: HealthContract = serde_json::from_str(
            r#"{
              "schema": "nod-health/v1",
              "healthChecks": {
                "enable": true,
                "timeoutSecs": 30,
                "settleSecs": 12,
                "systemd": {"requiredUnits": ["podman-web.service"]},
                "tcpPorts": [8080],
                "httpProbes": [{"url": "http://127.0.0.1:8080/", "expectedStatus": 200}],
                "customProbes": [],
                "origins": {}
              },
              "origins": {"podman-web.service": "nod.deviceProfile.containers.web"}
            }"#,
        )
        .unwrap();
        contract.validate().unwrap();
        let checks = contract.into_health_config();
        assert_eq!(checks.settle_secs, Some(12));
        assert_eq!(
            checks.origins.get("podman-web.service").map(String::as_str),
            Some("nod.deviceProfile.containers.web")
        );
        assert_eq!(
            checks.systemd.required_units.as_deref(),
            Some(&["podman-web.service".to_string()][..])
        );

        let wrong = serde_json::from_str::<HealthContract>(
            r#"{"schema":"nod-health/v2","healthChecks":{"systemd":{}},"origins":{}}"#,
        )
        .unwrap();
        assert!(wrong.validate().is_err());
        assert!(serde_json::from_str::<HealthContract>(
            r#"{"schema":"nod-health/v1","healthChecks":{"systemd":{}},"origins":{},"extra":1}"#
        )
        .is_err());
    }

    #[test]
    fn findings_name_the_setting_and_keep_the_raw_problem() {
        let mut origins = BTreeMap::new();
        origins.insert(
            "podman-web.service".to_string(),
            "nod.deviceProfile.containers.web".to_string(),
        );
        origins.insert(
            "http http://127.0.0.1:8080/".to_string(),
            "nod.deviceProfile.containers.web.health.http".to_string(),
        );
        origins.insert(
            "tcp port 8080".to_string(),
            "nod.deviceProfile.containers.web.health.tcpPort".to_string(),
        );

        let unit = finding_for_problem("podman-web.service", &origins);
        assert_eq!(
            unit.setting.as_deref(),
            Some("nod.deviceProfile.containers.web")
        );
        assert!(
            unit.summary.contains("keeps restarting"),
            "{}",
            unit.summary
        );
        assert!(unit.summary.contains("nod.deviceProfile.containers.web"));

        let http = finding_for_problem(
            "http http://127.0.0.1:8080/: expected 200, got 500",
            &origins,
        );
        assert_eq!(
            http.setting.as_deref(),
            Some("nod.deviceProfile.containers.web.health.http")
        );
        assert!(http.summary.contains("readiness"), "{}", http.summary);

        let port = finding_for_problem("tcp port 8080: not listening", &origins);
        assert_eq!(
            port.setting.as_deref(),
            Some("nod.deviceProfile.containers.web.health.tcpPort")
        );
        let unit_problem =
            finding_for_problem("unit podman-web.service: failed (failed)", &origins);
        assert_eq!(
            unit_problem.setting.as_deref(),
            Some("nod.deviceProfile.containers.web")
        );
        let unknown = finding_for_problem("something else", &origins);
        assert_eq!(unknown.setting, None);
        assert_eq!(unknown.summary, "something else");
    }

    #[test]
    fn post_switch_counters_replace_pre_activation_touched_counters() {
        let mut pre = snapshot(&[], &[]);
        pre.counters.insert("podman-web.service".into(), 8);
        pre.counters.insert("other.service".into(), 3);
        let mut post = snapshot(&[], &[]);
        post.counters.insert("podman-web.service".into(), 0);
        post.counters.insert("other.service".into(), 9);

        let merged =
            baseline_with_post_switch_counters(Some(&pre), &post, &["podman-web.service".into()]);
        assert_eq!(merged.counters.get("podman-web.service"), Some(&0));
        assert_eq!(merged.counters.get("other.service"), Some(&3));

        let mut current = snapshot(&[], &[]);
        current.counters.insert("podman-web.service".into(), 0);
        current.counters.insert("other.service".into(), 3);
        assert_eq!(
            verdict_against(Some(&merged), &current, 0),
            HealthVerdict::Healthy
        );
    }

    #[test]
    fn settle_verdict_fails_early_on_failed_required_unit_or_counter_rise() {
        let mut baseline = snapshot(&[], &[]);
        baseline.counters.insert("web.service".into(), 0);
        let required = vec!["web.service".to_string()];

        let transient = snapshot(&["readiness"], &[]);
        let mut ready = snapshot(&[], &[]);
        ready.counters.insert("web.service".into(), 0);
        // A readiness failure that resolves by the final sample is healthy.
        assert_eq!(
            settle_verdict(&baseline, &[transient, ready.clone()], 0, &required),
            HealthVerdict::Healthy
        );

        let mut failed = snapshot(&[], &[]);
        failed
            .problems
            .push("unit web.service: failed (failed)".into());
        // Early failure returns before a later healthy sample.
        assert!(settle_verdict(&baseline, &[failed, ready], 0, &required).is_failure());

        let mut looping = snapshot(&[], &[]);
        looping.counters.insert("web.service".into(), 1);
        let verdict = settle_verdict(&baseline, &[looping, snapshot(&[], &[])], 0, &required);
        assert!(verdict.is_failure());
    }

    #[test]
    fn settle_verdict_judges_the_final_readiness_sample() {
        let baseline = snapshot(&[], &[]);
        let required = vec!["web.service".to_string()];
        let mut ready = snapshot(&[], &[]);
        ready.problems.clear();
        let not_ready = snapshot(&["http http://127.0.0.1:8080/: expected 200, got 503"], &[]);
        let verdict = settle_verdict(&baseline, &[ready, not_ready.clone()], 0, &required);
        assert!(verdict.is_failure());
        assert!(verdict
            .problems()
            .iter()
            .any(|problem| problem.contains("got 503")));
    }
}
