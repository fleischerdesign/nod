//! Boot assessment, bootspec comparison and device layout contracts (ADR-099).
//!
//! Pure domain logic for the base/runtime update path:
//! - loader entry filename parsing (`nixos-<hash>(+L(-D)?)?.conf`);
//! - bootspec (`boot.json`) kernel/initrd/parameters comparison;
//! - classification of the booted state (`Consistent`, `PendingBless`,
//!   `Fallback { target, booted }`, `Unknown`);
//! - strict `/etc/nod/boot-assessment.json` and
//!   `/etc/nod/device-layout.json` contracts;
//! - durable `private/boot-assessment.json` state (schema v1).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::errors::NodError;
use crate::time::Timestamp;

/// Schema identifier of `/etc/nod/boot-assessment.json` (ADR-099).
pub const BOOT_ASSESSMENT_CONTRACT_SCHEMA: &str = "nod-boot-assessment/v1";
/// Schema version of `<state>/private/boot-assessment.json`.
pub const BOOT_ASSESSMENT_STATE_SCHEMA_VERSION: u32 = 1;
/// Maximum retained boot assessment outcomes.
pub const MAX_BOOT_ASSESSMENT_OUTCOMES: usize = 32;
/// Stable error code for an invalid boot assessment state document.
pub const BOOT_ASSESSMENT_STATE_INVALID_CODE: &str = "gitops.boot_assessment_state_invalid";
/// Stable error code when a release changes the device layout.
pub const PULL_LAYOUT_INCOMPATIBLE_CODE: &str = "gitops.pull_layout_incompatible";
/// Layout version a device image installs and must keep in place.
pub const DEVICE_LAYOUT_VERSION: u32 = 1;
/// Stable reason code for a boot fallback audit/outcome.
pub const BOOT_FALLBACK_REASON: &str = "boot_fallback";

/// Strict `/etc/nod/boot-assessment.json` contract read from the closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootAssessmentContract {
    /// Schema identifier, must be [`BOOT_ASSESSMENT_CONTRACT_SCHEMA`].
    pub schema: String,
    /// Whether boot assessment reconciliation is enabled.
    pub enabled: bool,
    /// Boot attempts per generation (1..=10).
    pub tries: u32,
    /// Units the boot check requires.
    #[serde(default)]
    pub required_units: Vec<String>,
    /// Stable-active window in seconds (1..=600).
    pub settle_secs: u32,
    /// Opt-in automatic reboot after a boot-relevant change.
    #[serde(default)]
    pub reboot_after_boot_change: bool,
}

impl BootAssessmentContract {
    /// Parses and validates a contract document.
    pub fn parse(raw: &[u8], source: &str) -> Result<Self, NodError> {
        let contract: Self = serde_json::from_slice(raw).map_err(|error| {
            NodError::config(format!(
                "invalid boot assessment contract {source}: {error}"
            ))
        })?;
        contract.validate()?;
        Ok(contract)
    }

    /// Validates schema, ranges and unit names.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.schema != BOOT_ASSESSMENT_CONTRACT_SCHEMA {
            return Err(NodError::config(format!(
                "unsupported boot assessment contract schema `{}` (expected `{BOOT_ASSESSMENT_CONTRACT_SCHEMA}`)",
                self.schema
            )));
        }
        if !(1..=10).contains(&self.tries) {
            return Err(NodError::config(
                "boot assessment contract tries must be 1..=10",
            ));
        }
        if !(1..=600).contains(&self.settle_secs) {
            return Err(NodError::config(
                "boot assessment contract settleSecs must be 1..=600",
            ));
        }
        if self.required_units.len() > 64 {
            return Err(NodError::config(
                "boot assessment contract requiredUnits exceeds 64 entries",
            ));
        }
        for unit in &self.required_units {
            if unit.trim().is_empty()
                || unit.trim() != unit
                || unit.len() > 256
                || unit
                    .chars()
                    .any(|value| value.is_control() || value.is_whitespace())
            {
                return Err(NodError::config(
                    "boot assessment contract requiredUnits must list non-empty unit names without whitespace or control characters",
                ));
            }
        }
        Ok(())
    }
}

/// Strict `/etc/nod/device-layout.json` contract written by `nod.deviceImage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceLayoutContract {
    /// Disk layout version; layout v1 is updateable in place for life.
    pub layout_version: u32,
    /// ESP filesystem label expected on the device.
    pub esp_label: String,
    /// Root filesystem label expected on the device.
    pub root_label: String,
}

impl DeviceLayoutContract {
    /// Parses a layout contract, refusing malformed or unsupported layouts.
    pub fn parse(raw: &[u8], source: &str) -> Result<Self, NodError> {
        let layout: Self = serde_json::from_slice(raw).map_err(|error| {
            layout_incompatible(format!("invalid device layout contract {source}: {error}"))
        })?;
        layout.validate()?;
        Ok(layout)
    }

    /// Validates the layout version and labels.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.layout_version != DEVICE_LAYOUT_VERSION {
            return Err(layout_incompatible(format!(
                "layout version {} is not supported in place (expected {DEVICE_LAYOUT_VERSION}); reflash the image instead",
                self.layout_version
            )));
        }
        if self.esp_label.trim().is_empty()
            || self.esp_label.len() > 11
            || !self.esp_label.bytes().all(|byte| {
                byte.is_ascii_uppercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
        {
            return Err(layout_incompatible(format!(
                "device layout espLabel `{}` is invalid",
                self.esp_label
            )));
        }
        if self.root_label.trim().is_empty()
            || self.root_label.len() > 16
            || !self.root_label.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
        {
            return Err(layout_incompatible(format!(
                "device layout rootLabel `{}` is invalid",
                self.root_label
            )));
        }
        Ok(())
    }

    /// Compares the target layout with the mounted filesystem labels.
    pub fn check_compatible(&self, mounted: &MountedLayout) -> Result<(), NodError> {
        self.validate()?;
        if mounted.root_label.as_deref() != Some(self.root_label.as_str()) {
            return Err(layout_incompatible(format!(
                "release root label `{}` does not match mounted root label `{}`",
                self.root_label,
                mounted.root_label.as_deref().unwrap_or("unknown")
            )));
        }
        if mounted.esp_label.as_deref() != Some(self.esp_label.as_str()) {
            return Err(layout_incompatible(format!(
                "release ESP label `{}` does not match mounted ESP label `{}`",
                self.esp_label,
                mounted.esp_label.as_deref().unwrap_or("unknown")
            )));
        }
        Ok(())
    }
}

fn layout_incompatible(detail: impl Into<String>) -> NodError {
    NodError::gitops(PULL_LAYOUT_INCOMPATIBLE_CODE, detail)
}

/// Labels of the mounted root and boot filesystems.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MountedLayout {
    /// Filesystem label of `/`.
    pub root_label: Option<String>,
    /// Filesystem label of `/boot`.
    pub esp_label: Option<String>,
}

/// Parsed systemd-boot entry filename (`nixos-<hash>(+L(-D)?)?.conf`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoaderEntryName {
    /// Content hash of the entry file (64 lowercase hex characters).
    pub content_hash: String,
    /// Remaining tries (`+L`), when the entry still counts tries.
    pub tries_left: Option<u32>,
    /// Tries already consumed (`-D`), when present.
    pub tries_failed: Option<u32>,
}

impl LoaderEntryName {
    /// Whether the entry name still carries a boot counter.
    pub fn has_counter(&self) -> bool {
        self.tries_left.is_some() || self.tries_failed.is_some()
    }

    /// Remaining tries (0 when absent or exhausted).
    pub fn remaining_tries(&self) -> u32 {
        self.tries_left.unwrap_or(0)
    }

    /// Whether the entry has exhausted its tries and is marked bad.
    pub fn is_exhausted(&self) -> bool {
        match (self.tries_left, self.tries_failed) {
            (Some(left), _) => left == 0,
            (None, Some(failed)) => failed > 0,
            _ => false,
        }
    }
}

/// Parses a systemd-boot loader entry filename written by NixOS.
///
/// Accepts `nixos-<64 lowercase hex>` with an optional `+<tries_left>` and
/// optional `-<tries_done>` counter suffix, always ending in `.conf`.
pub fn parse_loader_entry_name(name: &str) -> Option<LoaderEntryName> {
    let stem = name.strip_suffix(".conf")?;
    let rest = stem.strip_prefix("nixos-")?;
    let hash_len = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        .count();
    if hash_len != 64 {
        return None;
    }
    let content_hash = rest[..hash_len].to_string();
    let suffix = &rest[hash_len..];
    if suffix.is_empty() {
        return Some(LoaderEntryName {
            content_hash,
            tries_left: None,
            tries_failed: None,
        });
    }
    if let Some(after_plus) = suffix.strip_prefix('+') {
        let (left_text, failed_text) = match after_plus.split_once('-') {
            Some((left, failed)) => (left, Some(failed)),
            None => (after_plus, None),
        };
        if left_text.is_empty() || !left_text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let tries_left = left_text.parse::<u32>().ok()?;
        let tries_failed = match failed_text {
            Some(text) => {
                if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                Some(text.parse::<u32>().ok()?)
            }
            None => None,
        };
        return Some(LoaderEntryName {
            content_hash,
            tries_left: Some(tries_left),
            tries_failed,
        });
    }
    if let Some(failed_text) = suffix.strip_prefix('-') {
        if failed_text.is_empty() || !failed_text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        return Some(LoaderEntryName {
            content_hash,
            tries_left: None,
            tries_failed: Some(failed_text.parse::<u32>().ok()?),
        });
    }
    None
}

/// One `/boot/loader/entries/*.conf` entry observed on the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoaderEntry {
    /// Entry filename (for example `nixos-<hash>+2.conf`).
    pub name: String,
    /// `init=` kernel parameter parsed from the entry (`options` line).
    pub init: Option<String>,
}

/// Bootspec essentials compared between booted and current systems.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootSpec {
    /// Kernel store path.
    pub kernel: String,
    /// Initrd store path.
    pub initrd: String,
    /// Kernel command-line parameters.
    #[serde(rename = "kernelParams", default)]
    pub kernel_params: Vec<String>,
}

/// Differences between two bootspecs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BootSpecDiff {
    pub kernel_changed: bool,
    pub initrd_changed: bool,
    pub kernel_params_changed: bool,
}

impl BootSpecDiff {
    /// Whether any boot-relevant field changed.
    pub fn changed(self) -> bool {
        self.kernel_changed || self.initrd_changed || self.kernel_params_changed
    }
}

impl BootSpec {
    /// Parses the `org.nixos.bootspec.v1` section of a NixOS `boot.json`.
    pub fn from_json_str(raw: &str) -> Result<Self, NodError> {
        let value: serde_json::Value = serde_json::from_str(raw)
            .map_err(|error| NodError::config(format!("invalid bootspec JSON: {error}")))?;
        let section = value
            .get("org.nixos.bootspec.v1")
            .ok_or_else(|| NodError::config("bootspec has no org.nixos.bootspec.v1 section"))?;
        serde_json::from_value(section.clone())
            .map_err(|error| NodError::config(format!("invalid bootspec section: {error}")))
    }

    /// Compares `self` (usually booted) with `other` (usually current).
    pub fn diff(&self, other: &BootSpec) -> BootSpecDiff {
        BootSpecDiff {
            kernel_changed: self.kernel != other.kernel,
            initrd_changed: self.initrd != other.initrd,
            kernel_params_changed: self.kernel_params != other.kernel_params,
        }
    }
}

/// Snapshot of the local boot environment read by `BootLoaderPort`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootLoaderSnapshot {
    /// Canonical store path booted from (`/run/booted-system`).
    pub booted_closure: Option<String>,
    /// Canonical current system profile target
    /// (`/nix/var/nix/profiles/system`).
    pub profile_closure: Option<String>,
    /// Loader entries from `/boot/loader/entries`.
    pub entries: Vec<LoaderEntry>,
    /// Value of the `LoaderBootCountPath` EFI variable, when readable.
    pub loader_boot_count_path: Option<String>,
    /// Bootspec of the booted system.
    pub booted_bootspec: Option<BootSpec>,
    /// Bootspec of the current profile system.
    pub current_bootspec: Option<BootSpec>,
}

/// Classification of the local boot state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootAssessmentClassification {
    /// Booted generation matches the profile and is blessed (no counter).
    Consistent,
    /// Booted generation matches the profile but still carries a boot counter.
    PendingBless,
    /// The profile generation failed to boot and the booted generation is the
    /// older fallback.
    Fallback {
        /// Newer closure that failed to boot (profile target).
        target: String,
        /// Older closure that booted instead.
        booted: String,
    },
    /// Missing or ambiguous boot information.
    Unknown,
}

impl BootAssessmentClassification {
    /// Stable status label.
    pub fn label(&self) -> &'static str {
        match self {
            BootAssessmentClassification::Consistent => "consistent",
            BootAssessmentClassification::PendingBless => "pending_bless",
            BootAssessmentClassification::Fallback { .. } => "fallback",
            BootAssessmentClassification::Unknown => "unknown",
        }
    }
}

fn entry_for_closure<'a>(
    entries: &'a [LoaderEntry],
    closure: &str,
) -> Option<(&'a LoaderEntry, LoaderEntryName)> {
    let expected_init = format!("{closure}/init");
    entries.iter().find_map(|entry| {
        if entry.init.as_deref() != Some(expected_init.as_str()) {
            return None;
        }
        let parsed = parse_loader_entry_name(&entry.name)?;
        Some((entry, parsed))
    })
}

/// Classifies the booted state from a boot loader snapshot.
pub fn classify_boot_snapshot(snapshot: &BootLoaderSnapshot) -> BootAssessmentClassification {
    let (Some(booted), Some(profile)) = (
        snapshot.booted_closure.as_deref(),
        snapshot.profile_closure.as_deref(),
    ) else {
        return BootAssessmentClassification::Unknown;
    };
    if booted == profile {
        let Some((_, name)) = entry_for_closure(&snapshot.entries, booted) else {
            return BootAssessmentClassification::Unknown;
        };
        if name.has_counter() {
            return BootAssessmentClassification::PendingBless;
        }
        return BootAssessmentClassification::Consistent;
    }
    let Some((_, profile_entry)) = entry_for_closure(&snapshot.entries, profile) else {
        return BootAssessmentClassification::Unknown;
    };
    if !profile_entry.is_exhausted() {
        return BootAssessmentClassification::Unknown;
    }
    if entry_for_closure(&snapshot.entries, booted).is_none() {
        return BootAssessmentClassification::Unknown;
    }
    BootAssessmentClassification::Fallback {
        target: profile.to_string(),
        booted: booted.to_string(),
    }
}

/// Whether the current profile changes kernel, initrd or kernel parameters
/// relative to the booted system.
pub fn boot_change_pending(snapshot: &BootLoaderSnapshot) -> bool {
    match (&snapshot.booted_bootspec, &snapshot.current_bootspec) {
        (Some(booted), Some(current)) => booted.diff(current).changed(),
        _ => false,
    }
}

/// Kind of recorded boot assessment outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BootAssessmentOutcomeKind {
    /// The profile generation failed to boot and the device fell back.
    BootFallback,
    /// A boot-relevant reboot completed successfully (slice 5).
    BootVerified,
}

impl BootAssessmentOutcomeKind {
    /// Stable snake_case label.
    pub fn as_str(self) -> &'static str {
        match self {
            BootAssessmentOutcomeKind::BootFallback => "boot_fallback",
            BootAssessmentOutcomeKind::BootVerified => "boot_verified",
        }
    }
}

/// One recorded boot assessment outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BootAssessmentOutcome {
    /// Outcome kind.
    pub outcome: BootAssessmentOutcomeKind,
    /// Profile closure that failed (fallback target), when applicable.
    #[serde(default)]
    pub target_closure: Option<String>,
    /// Booted fallback closure, when applicable.
    #[serde(default)]
    pub booted_closure: Option<String>,
    /// Stable reason code, when applicable.
    #[serde(default)]
    pub reason_code: Option<String>,
    /// Safe bounded detail (never secrets).
    #[serde(default)]
    pub detail: Option<String>,
    /// Time the outcome was recorded.
    pub at: Timestamp,
}

impl BootAssessmentOutcome {
    /// Validates bounded fields.
    pub fn validate(&self) -> Result<(), NodError> {
        if let Some(target) = &self.target_closure {
            validate_state_text("outcome target_closure", target, 2048)?;
        }
        if let Some(booted) = &self.booted_closure {
            validate_state_text("outcome booted_closure", booted, 2048)?;
        }
        if let Some(reason) = &self.reason_code {
            validate_state_text("outcome reason_code", reason, 256)?;
        }
        if let Some(detail) = &self.detail {
            validate_state_text("outcome detail", detail, 4096)?;
        }
        Ok(())
    }
}

/// Durable record of a reboot requested after a boot-relevant change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AwaitingReboot {
    /// Permit whose healthy switch requested the reboot, when known.
    #[serde(default)]
    pub permit_id: Option<String>,
    /// Target closure that was activated and needs a reboot to boot.
    pub target_closure: String,
    /// Closure captured before activation, for ADR-098 rollback.
    #[serde(default)]
    pub previous_closure: Option<String>,
    /// Request time.
    pub requested_at: Timestamp,
}

impl AwaitingReboot {
    /// Validates bounded fields.
    pub fn validate(&self) -> Result<(), NodError> {
        if let Some(permit_id) = &self.permit_id {
            validate_state_text("awaiting_reboot permit_id", permit_id, 512)?;
        }
        validate_state_text("awaiting_reboot target_closure", &self.target_closure, 2048)?;
        if let Some(previous) = &self.previous_closure {
            validate_state_text("awaiting_reboot previous_closure", previous, 2048)?;
        }
        Ok(())
    }
}

/// Persisted boot assessment state (`private/boot-assessment.json`, v1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BootAssessmentState {
    /// Schema version, always [`BOOT_ASSESSMENT_STATE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Bounded recent outcomes (oldest first).
    #[serde(default)]
    pub outcomes: Vec<BootAssessmentOutcome>,
    /// Reboot requested after a healthy boot-relevant change (slice 5).
    #[serde(default)]
    pub awaiting_reboot: Option<AwaitingReboot>,
}

impl Default for BootAssessmentState {
    fn default() -> Self {
        Self::new()
    }
}

impl BootAssessmentState {
    /// Creates an empty v1 state.
    pub fn new() -> Self {
        Self {
            schema_version: BOOT_ASSESSMENT_STATE_SCHEMA_VERSION,
            outcomes: Vec::new(),
            awaiting_reboot: None,
        }
    }

    /// Validates schema, bounds and field consistency; malformed state fails
    /// closed.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.schema_version != BOOT_ASSESSMENT_STATE_SCHEMA_VERSION {
            return Err(NodError::gitops(
                BOOT_ASSESSMENT_STATE_INVALID_CODE,
                format!(
                    "unsupported boot assessment state schema version {}",
                    self.schema_version
                ),
            ));
        }
        if self.outcomes.len() > MAX_BOOT_ASSESSMENT_OUTCOMES {
            return Err(NodError::gitops(
                BOOT_ASSESSMENT_STATE_INVALID_CODE,
                format!("boot assessment outcomes exceed {MAX_BOOT_ASSESSMENT_OUTCOMES} entries"),
            ));
        }
        for outcome in &self.outcomes {
            outcome.validate()?;
        }
        if let Some(awaiting) = &self.awaiting_reboot {
            awaiting.validate()?;
        }
        Ok(())
    }

    /// Appends one outcome, retaining the newest bounded history.
    pub fn push_outcome(&mut self, outcome: BootAssessmentOutcome) {
        self.outcomes.push(outcome);
        let excess = self
            .outcomes
            .len()
            .saturating_sub(MAX_BOOT_ASSESSMENT_OUTCOMES);
        if excess > 0 {
            self.outcomes.drain(0..excess);
        }
    }

    /// Most recent recorded outcome.
    pub fn last_outcome(&self) -> Option<&BootAssessmentOutcome> {
        self.outcomes.last()
    }
}

fn validate_state_text(field: &str, value: &str, max_len: usize) -> Result<(), NodError> {
    if value.trim().is_empty() || value.len() > max_len || value.chars().any(char::is_control) {
        return Err(NodError::gitops(
            BOOT_ASSESSMENT_STATE_INVALID_CODE,
            format!(
                "boot assessment state {field} is empty, too long or contains control characters"
            ),
        ));
    }
    Ok(())
}

/// Additive pull-status view of boot assessment (`boot_assessment`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BootAssessmentStatus {
    /// Classification label (`consistent`, `pending_bless`, `fallback`,
    /// `unknown`).
    #[serde(default = "default_boot_assessment_label")]
    pub state: String,
    /// Whether kernel, initrd or kernel parameters differ between the booted
    /// system and the current profile.
    #[serde(default)]
    pub boot_change_pending: bool,
    /// Most recent recorded boot assessment outcome.
    #[serde(default)]
    pub last_outcome: Option<BootAssessmentOutcome>,
}

fn default_boot_assessment_label() -> String {
    BootAssessmentClassification::Unknown.label().to_string()
}

impl Default for BootAssessmentStatus {
    fn default() -> Self {
        Self {
            state: default_boot_assessment_label(),
            boot_change_pending: false,
            last_outcome: None,
        }
    }
}

/// Builds the additive status view from an optional snapshot and state.
pub fn boot_assessment_status(
    snapshot: Option<&BootLoaderSnapshot>,
    state: &BootAssessmentState,
) -> BootAssessmentStatus {
    let (state_label, boot_change_pending) = match snapshot {
        Some(snapshot) => (
            classify_boot_snapshot(snapshot).label().to_string(),
            boot_change_pending(snapshot),
        ),
        None => (
            BootAssessmentClassification::Unknown.label().to_string(),
            false,
        ),
    };
    BootAssessmentStatus {
        state: state_label,
        boot_change_pending,
        last_outcome: state.last_outcome().cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn hash() -> String {
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string()
    }

    fn entry(name: &str, init: &str) -> LoaderEntry {
        LoaderEntry {
            name: name.to_string(),
            init: Some(init.to_string()),
        }
    }

    fn spec(kernel: &str, initrd: &str, params: &[&str]) -> BootSpec {
        BootSpec {
            kernel: kernel.to_string(),
            initrd: initrd.to_string(),
            kernel_params: params.iter().map(|value| value.to_string()).collect(),
        }
    }

    #[test]
    fn loader_entry_name_parser_accepts_counters_blessed_and_rejects_malformed() {
        let blessed = parse_loader_entry_name(&format!("nixos-{}.conf", hash())).unwrap();
        assert_eq!(blessed.content_hash, hash());
        assert!(!blessed.has_counter());
        assert!(!blessed.is_exhausted());
        assert_eq!(blessed.remaining_tries(), 0);

        let fresh = parse_loader_entry_name(&format!("nixos-{}+3.conf", hash())).unwrap();
        assert_eq!(fresh.tries_left, Some(3));
        assert_eq!(fresh.tries_failed, None);
        assert!(fresh.has_counter());
        assert!(!fresh.is_exhausted());
        assert_eq!(fresh.remaining_tries(), 3);

        let partial = parse_loader_entry_name(&format!("nixos-{}+2-1.conf", hash())).unwrap();
        assert_eq!(partial.tries_left, Some(2));
        assert_eq!(partial.tries_failed, Some(1));
        assert!(!partial.is_exhausted());

        let exhausted = parse_loader_entry_name(&format!("nixos-{}-2.conf", hash())).unwrap();
        assert_eq!(exhausted.tries_left, None);
        assert_eq!(exhausted.tries_failed, Some(2));
        assert!(exhausted.is_exhausted());
        assert_eq!(exhausted.remaining_tries(), 0);

        let zero = parse_loader_entry_name(&format!("nixos-{}+0-2.conf", hash())).unwrap();
        assert!(zero.is_exhausted());

        for malformed in [
            format!("nixos-{}.conf.bak", hash()),
            format!("other-{}.conf", hash()),
            format!("nixos-{}.txt", hash()),
            format!("nixos-{}.conf", "A".repeat(64)),
            format!("nixos-{}.conf", "0".repeat(63)),
            format!("nixos-{}+.conf", hash()),
            format!("nixos-{}+x.conf", hash()),
            format!("nixos-{}+2-.conf", hash()),
            format!("nixos-{}+2-1-3.conf", hash()),
            format!("nixos-{}-.conf", hash()),
            format!("nixos-{}+2extra.conf", hash()),
        ] {
            assert!(
                parse_loader_entry_name(&malformed).is_none(),
                "expected malformed entry: {malformed}"
            );
        }
    }

    #[test]
    fn bootspec_compare_detects_kernel_initrd_and_parameter_changes() {
        let base = spec(
            "/nix/store/k1/bzImage",
            "/nix/store/i1/initrd",
            &["quiet", "root=fstab"],
        );
        assert!(!base.diff(&base).changed());

        let kernel = spec(
            "/nix/store/k2/bzImage",
            "/nix/store/i1/initrd",
            &["quiet", "root=fstab"],
        );
        let diff = base.diff(&kernel);
        assert!(diff.kernel_changed && !diff.initrd_changed && !diff.kernel_params_changed);

        let initrd = spec(
            "/nix/store/k1/bzImage",
            "/nix/store/i2/initrd",
            &["quiet", "root=fstab"],
        );
        let diff = base.diff(&initrd);
        assert!(!diff.kernel_changed && diff.initrd_changed && !diff.kernel_params_changed);

        let params = spec(
            "/nix/store/k1/bzImage",
            "/nix/store/i1/initrd",
            &["quiet", "root=fstab", "panic=5"],
        );
        let diff = base.diff(&params);
        assert!(!diff.kernel_changed && !diff.initrd_changed && diff.kernel_params_changed);

        let raw = r#"{
          "org.nixos.bootspec.v1": {
            "kernel": "/nix/store/k1/bzImage",
            "initrd": "/nix/store/i1/initrd",
            "kernelParams": ["quiet", "root=fstab"],
            "label": "ignored",
            "system": "x86_64-linux"
          },
          "org.nixos.specialisation.v1": {}
        }"#;
        assert_eq!(BootSpec::from_json_str(raw).unwrap(), base);

        let snapshot = BootLoaderSnapshot {
            booted_closure: Some("/nix/store/a-system".into()),
            profile_closure: Some("/nix/store/b-system".into()),
            booted_bootspec: Some(base.clone()),
            current_bootspec: Some(kernel),
            ..Default::default()
        };
        assert!(boot_change_pending(&snapshot));
        let same = BootLoaderSnapshot {
            current_bootspec: Some(base),
            ..snapshot
        };
        assert!(!boot_change_pending(&same));
        assert!(!boot_change_pending(&BootLoaderSnapshot::default()));
    }

    #[test]
    fn classification_matrix_covers_consistent_pending_bless_fallback_and_unknown() {
        let a = "/nix/store/aaaaaaaa-system";
        let b = "/nix/store/bbbbbbbb-system";
        let a_entry = format!("nixos-{}.conf", hash());
        let a_init = format!("{a}/init");
        let b_init = format!("{b}/init");

        // Same booted/profile, counter removed: consistent.
        let snapshot = BootLoaderSnapshot {
            booted_closure: Some(a.into()),
            profile_closure: Some(a.into()),
            entries: vec![entry(&a_entry, &a_init)],
            ..Default::default()
        };
        assert_eq!(
            classify_boot_snapshot(&snapshot),
            BootAssessmentClassification::Consistent
        );

        // Same booted/profile, counter still present: pending bless.
        let snapshot = BootLoaderSnapshot {
            entries: vec![entry(&format!("nixos-{}+2.conf", hash()), &a_init)],
            ..snapshot
        };
        assert_eq!(
            classify_boot_snapshot(&snapshot),
            BootAssessmentClassification::PendingBless
        );

        // Profile entry exhausted while an older entry booted: fallback.
        let b_entry_hash = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let snapshot = BootLoaderSnapshot {
            booted_closure: Some(a.into()),
            profile_closure: Some(b.into()),
            entries: vec![
                entry(&a_entry, &a_init),
                entry(&format!("nixos-{b_entry_hash}-2.conf"), &b_init),
            ],
            ..Default::default()
        };
        assert_eq!(
            classify_boot_snapshot(&snapshot),
            BootAssessmentClassification::Fallback {
                target: b.into(),
                booted: a.into(),
            }
        );

        // Profile entry has tries left (for example a live switch pending
        // reboot): not a fallback.
        let pending_reboot = BootLoaderSnapshot {
            entries: vec![
                entry(&a_entry, &a_init),
                entry(&format!("nixos-{b_entry_hash}+2.conf"), &b_init),
            ],
            ..snapshot.clone()
        };
        assert_eq!(
            classify_boot_snapshot(&pending_reboot),
            BootAssessmentClassification::Unknown
        );

        // Booted entry missing from loader entries: unknown.
        let missing_entry = BootLoaderSnapshot {
            entries: vec![entry(&format!("nixos-{b_entry_hash}-2.conf"), &b_init)],
            ..snapshot
        };
        assert_eq!(
            classify_boot_snapshot(&missing_entry),
            BootAssessmentClassification::Unknown
        );

        assert_eq!(
            classify_boot_snapshot(&BootLoaderSnapshot::default()),
            BootAssessmentClassification::Unknown
        );
    }

    #[test]
    fn contract_and_layout_validation_fail_closed() {
        let contract = BootAssessmentContract {
            schema: BOOT_ASSESSMENT_CONTRACT_SCHEMA.into(),
            enabled: true,
            tries: 3,
            required_units: vec!["nod-daemon.service".into()],
            settle_secs: 30,
            reboot_after_boot_change: false,
        };
        contract.validate().unwrap();
        assert!(BootAssessmentContract {
            tries: 0,
            ..contract.clone()
        }
        .validate()
        .is_err());
        assert!(BootAssessmentContract {
            tries: 11,
            ..contract.clone()
        }
        .validate()
        .is_err());
        assert!(BootAssessmentContract {
            settle_secs: 0,
            ..contract.clone()
        }
        .validate()
        .is_err());
        assert!(BootAssessmentContract {
            schema: "nod-boot-assessment/v2".into(),
            ..contract.clone()
        }
        .validate()
        .is_err());
        let unknown = br#"{"schema":"nod-boot-assessment/v1","enabled":true,"tries":3,"settleSecs":30,"extra":1}"#;
        assert!(BootAssessmentContract::parse(unknown, "test").is_err());

        let layout = DeviceLayoutContract {
            layout_version: 1,
            esp_label: "NOD-ESP".into(),
            root_label: "nod-root".into(),
        };
        layout.validate().unwrap();
        let mounted = MountedLayout {
            root_label: Some("nod-root".into()),
            esp_label: Some("NOD-ESP".into()),
        };
        layout.check_compatible(&mounted).unwrap();
        let wrong = MountedLayout {
            root_label: Some("other".into()),
            esp_label: Some("NOD-ESP".into()),
        };
        let error = layout.check_compatible(&wrong).unwrap_err();
        assert!(matches!(
            error,
            NodError::GitOps { ref code, .. } if code == PULL_LAYOUT_INCOMPATIBLE_CODE
        ));
        let version_error = DeviceLayoutContract {
            layout_version: 2,
            ..layout.clone()
        }
        .check_compatible(&mounted)
        .unwrap_err();
        assert!(matches!(
            version_error,
            NodError::GitOps { ref code, .. } if code == PULL_LAYOUT_INCOMPATIBLE_CODE
        ));
        let error = DeviceLayoutContract::parse(
            br#"{"layoutVersion":1,"espLabel":"NOD-ESP","rootLabel":"nod-root","extra":true}"#,
            "test",
        )
        .unwrap_err();
        assert!(matches!(
            error,
            NodError::GitOps { ref code, .. } if code == PULL_LAYOUT_INCOMPATIBLE_CODE
        ));
    }

    #[test]
    fn state_v1_round_trips_is_strict_and_bounded() {
        let mut state = BootAssessmentState::new();
        assert_eq!(state.schema_version, 1);
        state.push_outcome(BootAssessmentOutcome {
            outcome: BootAssessmentOutcomeKind::BootFallback,
            target_closure: Some("/nix/store/bad".into()),
            booted_closure: Some("/nix/store/good".into()),
            reason_code: Some(BOOT_FALLBACK_REASON.into()),
            detail: None,
            at: from_unix_secs(10),
        });
        state.awaiting_reboot = Some(AwaitingReboot {
            permit_id: Some("permit-1".into()),
            target_closure: "/nix/store/next".into(),
            previous_closure: Some("/nix/store/good".into()),
            requested_at: from_unix_secs(11),
        });
        state.validate().unwrap();
        let json = serde_json::to_string(&state).unwrap();
        let back: BootAssessmentState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
        assert_eq!(
            state.last_outcome().unwrap().outcome.as_str(),
            "boot_fallback"
        );

        let unknown =
            serde_json::from_str::<BootAssessmentState>(r#"{"schema_version":1,"unknown":true}"#);
        assert!(unknown.is_err());
        let wrong =
            serde_json::from_str::<BootAssessmentState>(r#"{"schema_version":2,"outcomes":[]}"#)
                .unwrap();
        let error = wrong.validate().unwrap_err();
        assert!(matches!(
            error,
            NodError::GitOps { ref code, .. } if code == BOOT_ASSESSMENT_STATE_INVALID_CODE
        ));

        let mut oversized = BootAssessmentState::new();
        for index in 0..(MAX_BOOT_ASSESSMENT_OUTCOMES + 2) {
            oversized.push_outcome(BootAssessmentOutcome {
                outcome: BootAssessmentOutcomeKind::BootFallback,
                target_closure: Some(format!("/nix/store/bad-{index}")),
                booted_closure: None,
                reason_code: Some(BOOT_FALLBACK_REASON.into()),
                detail: None,
                at: from_unix_secs(10),
            });
        }
        assert_eq!(oversized.outcomes.len(), MAX_BOOT_ASSESSMENT_OUTCOMES);
        assert_eq!(
            oversized.last_outcome().unwrap().target_closure.as_deref(),
            Some("/nix/store/bad-33")
        );
        oversized.validate().unwrap();

        let mut too_many = BootAssessmentState::new();
        too_many.outcomes = vec![
            BootAssessmentOutcome {
                outcome: BootAssessmentOutcomeKind::BootFallback,
                target_closure: None,
                booted_closure: None,
                reason_code: None,
                detail: None,
                at: from_unix_secs(10),
            };
            MAX_BOOT_ASSESSMENT_OUTCOMES + 1
        ];
        assert!(too_many.validate().is_err());
    }

    #[test]
    fn status_view_carries_classification_change_pending_and_last_outcome() {
        let mut state = BootAssessmentState::new();
        let snapshot = BootLoaderSnapshot {
            booted_closure: Some("/nix/store/a-system".into()),
            profile_closure: Some("/nix/store/a-system".into()),
            entries: vec![entry(
                &format!("nixos-{}.conf", hash()),
                "/nix/store/a-system/init",
            )],
            booted_bootspec: Some(spec("/k1", "/i1", &["quiet"])),
            current_bootspec: Some(spec("/k2", "/i1", &["quiet"])),
            ..Default::default()
        };
        let status = boot_assessment_status(Some(&snapshot), &state);
        assert_eq!(status.state, "consistent");
        assert!(status.boot_change_pending);
        assert!(status.last_outcome.is_none());

        state.push_outcome(BootAssessmentOutcome {
            outcome: BootAssessmentOutcomeKind::BootFallback,
            target_closure: Some("/nix/store/bad".into()),
            booted_closure: Some("/nix/store/a-system".into()),
            reason_code: Some(BOOT_FALLBACK_REASON.into()),
            detail: None,
            at: from_unix_secs(10),
        });
        let status = boot_assessment_status(None, &state);
        assert_eq!(status.state, "unknown");
        assert!(!status.boot_change_pending);
        assert_eq!(
            status.last_outcome.unwrap().outcome.as_str(),
            "boot_fallback"
        );
    }
}
