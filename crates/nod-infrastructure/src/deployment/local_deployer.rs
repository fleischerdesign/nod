//! Local deployer adapter: `sudo switch-to-configuration` on this machine.
//!
//! The reachability probe is local-only; remote nodes execute the same local
//! providers through their node protocol capabilities (ADR-001).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;

use crate::deployment::{
    activation,
    activation_record::{
        self, ActivationDone, ActivationRecord, ActivationRecordStore, DetachedWrapper,
    },
    host_lock::{self, LocalHostLock},
};
use nod_domain::errors::NodError;
use nod_domain::health::{DeploymentReport, HealthSnapshot, HealthVerdict};
use nod_domain::host::HostEntity;
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::time::{now as domain_now, Timestamp};

/// True when this process already holds root privileges.
///
/// `$USER` is unset in systemd and cron units and can lie under `su`, so the
/// effective uid is the only honest source. Reading it here is what keeps
/// `nod` working when it runs as a service instead of an interactive shell.
fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Builds a command that runs `program` directly as root and through `sudo`
/// otherwise. The elevation decision is a parameter, so it is testable without
/// actually holding either privilege.
fn privileged(program: &str, root: bool) -> Command {
    if root {
        Command::new(program)
    } else {
        let mut command = Command::new("sudo");
        command.arg(program);
        command
    }
}

/// Runs the activation, detached from this unit's control group when possible.
///
/// Activating the host that runs the daemon stops the daemon's own unit, and a
/// direct child would be killed with it. A root activation therefore goes
/// through a transient systemd unit; non-root or non-systemd hosts keep the
/// direct (sudo) call.
async fn activate(
    host: &HostEntity,
    switch_bin: &Path,
    action: &str,
    root: bool,
) -> std::io::Result<activation::Watched> {
    let program = switch_bin.to_str().unwrap_or_default();

    if root && Path::new("/run/systemd/system").is_dir() {
        let unit = format!(
            "nod-activate-{}-{}",
            sanitize_unit_name(&host.name),
            std::process::id()
        );
        let watched = activation::watch(Command::new("systemd-run").args([
            "--quiet",
            "--collect",
            "--wait",
            "--unit",
            &unit,
            "--property=Type=oneshot",
            // No `--pipe`: the unit's output must not depend on this process.
            // Activating the host that runs the daemon stops the daemon, and a
            // pipe to a dead parent makes the switch panic on its next write
            // (measured: status 101, mid-activation). The journal keeps the
            // output; the self host's touched set is empty by construction and
            // the startup self-check covers it (ADR-029).
            "--property=StandardOutput=journal",
            "--property=StandardError=journal",
            program,
            action,
        ]))
        .await;
        if let Ok(watched) = watched {
            return Ok(watched);
        }
        // No systemd-run or it refused: fall back to the direct call.
    }

    let mut command = privileged(program, root);
    command.arg(action);
    activation::watch(&mut command).await
}

/// Maps a host name onto the character set systemd accepts in a unit name.
fn sanitize_unit_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// Program and filesystem locations used by local activation.
///
/// The fields are fixed for the host in production and injectable in unit
/// tests so the detached activation flow can be exercised without touching
/// `/nix` or the real systemd instance.
#[derive(Debug, Clone)]
struct ActivationEnvironment {
    profile_path: PathBuf,
    current_system_path: PathBuf,
    systemd_run: Option<PathBuf>,
    systemctl: Option<PathBuf>,
    sh: Option<PathBuf>,
    nix_env: Option<PathBuf>,
    flock: Option<PathBuf>,
    detached: bool,
    activation_timeout: Duration,
    poll_interval: Duration,
    stale_launch_grace: Duration,
    /// Optional `PATH` override used by local health probes in tests.
    probe_path: Option<std::ffi::OsString>,
    /// Reboot-required marker path (injectable for tests).
    reboot_required_path: PathBuf,
}

impl ActivationEnvironment {
    fn detect() -> Self {
        let systemd_run = resolve_program("systemd-run");
        let systemctl = resolve_program("systemctl");
        let sh = resolve_program("sh").or_else(|| {
            Path::new("/bin/sh")
                .exists()
                .then(|| PathBuf::from("/bin/sh"))
        });
        let nix_env = resolve_program("nix-env");
        let flock = resolve_program("flock");
        let detached = running_as_root()
            && Path::new("/run/systemd/system").is_dir()
            && systemd_run.is_some()
            && sh.is_some()
            && flock.is_some();
        Self {
            profile_path: PathBuf::from("/nix/var/nix/profiles/system"),
            current_system_path: PathBuf::from("/run/current-system"),
            systemd_run,
            systemctl,
            sh,
            nix_env,
            flock,
            detached,
            activation_timeout: Duration::from_secs(600),
            poll_interval: Duration::from_millis(100),
            stale_launch_grace: Duration::from_secs(5),
            probe_path: None,
            reboot_required_path: PathBuf::from("/run/reboot-required"),
        }
    }

    /// Whether the running system asks for a reboot to complete the change.
    fn reboot_required(&self) -> bool {
        self.reboot_required_path.exists()
    }
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Resolves an executable through `PATH` and standard NixOS fallback paths.
fn resolve_program(name: &str) -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for dir in [
        "/run/current-system/sw/bin",
        "/nix/var/nix/profiles/default/bin",
        "/usr/bin",
        "/bin",
    ] {
        let candidate = Path::new(dir).join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn canonical_string(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

fn link_target_string(path: &Path) -> Option<String> {
    std::fs::canonicalize(path)
        .ok()
        .map(|target| target.display().to_string())
}

fn is_real_nixos_closure(closure: &Path) -> bool {
    closure.join("nixos-version").is_file()
}

/// How long the detached wrapper waited for the lock handoff from the
/// launcher. It is embedded in the generated script.
const DETACHED_LOCK_WAIT_SECS: u32 = 30;

/// Launches one detached transient activation unit with the caller's search
/// path preserved.
///
/// Transient systemd units do not inherit the daemon service's PATH by
/// default, while NixOS switch scripts and activation helpers rely on it for
/// `nix-env`/coreutils. Passing the daemon's PATH (and HOME when present)
/// explicitly keeps activation behavior identical whether the switch runs in
/// the daemon or in its detached unit.
async fn launch_detached_unit(
    systemd_run: &Path,
    sh: &Path,
    unit: &str,
    script: &str,
) -> std::io::Result<std::process::Output> {
    let mut command = Command::new(systemd_run);
    command.args([
        "--quiet",
        "--collect",
        "--no-block",
        "--unit",
        unit,
        "--property=Type=oneshot",
        "--property=StandardOutput=journal",
        "--property=StandardError=journal",
    ]);
    for key in ["PATH", "HOME"] {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() && !value.contains(['\n', '\r', '\0']) {
                command.arg(format!("--setenv={key}={value}"));
            }
        }
    }
    command
        .arg("--")
        .arg(sh)
        .arg("-c")
        .arg(script)
        .output()
        .await
}

/// Verifies the freshly activated local system against its baseline.
///
/// Returns the verdict; an `Err` means the probe itself could not run, which
/// the caller reports as `Unverified` rather than as a failed deployment.
async fn verify_local_health(
    host: &HostEntity,
    baseline: Option<&HealthSnapshot>,
    touched: &[String],
    lock_path: &Path,
    probe_path: Option<&std::ffi::OsStr>,
) -> Result<HealthVerdict, NodError> {
    use crate::health::probe;
    use nod_domain::health::{
        baseline_with_post_switch_counters, settle_early_failure, settle_verdict,
    };

    // Hold the deployment lock for the whole observation so a deployment
    // cannot start between probes and turn a partial sample into a verdict.
    let _lock = match host_lock::try_acquire_for_health(lock_path) {
        Ok(guard) => guard,
        Err(host_lock::LocalLockError::Busy) => {
            return Ok(HealthVerdict::Unverified {
                reason: host_lock::DEPLOYMENT_IN_PROGRESS_REASON.to_string(),
            });
        }
        Err(host_lock::LocalLockError::Io(error)) => {
            return Err(NodError::config(format!(
                "cannot acquire deployment lock {}: {error}",
                lock_path.display()
            )));
        }
    };

    // Sample taken right after the switch: restart counters for the units the
    // switch touched are compared against this sample, not the pre-activation
    // baseline (ADR-098).
    let post_switch = probe_local_snapshot(host, touched, probe_path).await?;
    let comparison_baseline = baseline_with_post_switch_counters(baseline, &post_switch, touched);
    let required = probe::required_units(host);
    let allowed = probe::max_restarts(host);
    let window = probe::settle_secs(host);

    if window == 0 {
        let final_sample = probe_local_snapshot(host, touched, probe_path).await?;
        return Ok(settle_verdict(
            &comparison_baseline,
            &[final_sample],
            allowed,
            &required,
        ));
    }

    let deadline = Instant::now() + Duration::from_secs(window);
    let mut samples = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(std::cmp::min(probe::SETTLE_SAMPLE_INTERVAL, remaining)).await;
        let sample = probe_local_snapshot(host, touched, probe_path).await?;
        let early = settle_early_failure(&comparison_baseline, &sample, allowed, &required);
        samples.push(sample);
        if early {
            break;
        }
    }
    if samples.is_empty() {
        samples.push(probe_local_snapshot(host, touched, probe_path).await?);
    }
    Ok(settle_verdict(
        &comparison_baseline,
        &samples,
        allowed,
        &required,
    ))
}

/// Runs the local probe commands and builds one snapshot for `touched` units.
async fn probe_local_snapshot(
    host: &HostEntity,
    touched: &[String],
    probe_path: Option<&std::ffi::OsStr>,
) -> Result<HealthSnapshot, NodError> {
    use crate::health::probe;

    let failed = run_local_probe(
        host,
        "systemctl",
        &["--failed", "--no-legend", "--plain"],
        probe_path,
    )
    .await?;
    let restarting = run_local_probe(
        host,
        "sh",
        &["-c", probe::RESTARTING_UNITS_COMMAND],
        probe_path,
    )
    .await?;
    let extra = match probe::extra_probe_command(host, touched) {
        Some(command) => run_local_probe(host, "sh", &["-c", &command], probe_path).await?,
        None => String::new(),
    };
    Ok(probe::snapshot(host, &failed, &restarting, &extra))
}

/// Observes the local host's health inputs, tolerating probe failures.
///
/// `None` means "could not observe", which the verdict treats as no baseline
/// rather than as a clean host.
async fn snapshot_local(
    host: &HostEntity,
    probe_path: Option<&std::ffi::OsStr>,
) -> Option<HealthSnapshot> {
    use crate::health::probe;

    if !probe::enabled(host) {
        return Some(HealthSnapshot::clean());
    }
    probe_local_snapshot(host, &[], probe_path).await.ok()
}

/// Runs one local probe command under the host's timeout, returning its stdout.
async fn run_local_probe(
    host: &HostEntity,
    program: &str,
    args: &[&str],
    probe_path: Option<&std::ffi::OsStr>,
) -> Result<String, NodError> {
    use crate::health::probe;

    let mut command = Command::new(program);
    command.args(args);
    if let Some(path) = probe_path {
        command.env("PATH", path);
    }
    let probe_run = tokio::time::timeout(probe::timeout(host), command.output()).await;

    match probe_run {
        Ok(Ok(output)) => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        Ok(Err(error)) => Err(NodError::health_check(format!(
            "cannot run the local health probe: {error}"
        ))),
        Err(_) => Err(NodError::health_check(format!(
            "health probe on {} timed out",
            host.name
        ))),
    }
}

/// Whether the activation/rollback lock is held in this process or by a
/// privileged child wrapper (non-root processes cannot create `/run/nod`).
enum ActivationLock {
    Held(#[allow(dead_code)] LocalHostLock),
    Elevated,
}

/// Deploys local hosts through `sudo <closure>/bin/switch-to-configuration`.
pub struct LocalDeployer {
    lock_path: PathBuf,
    environment: ActivationEnvironment,
}

impl LocalDeployer {
    pub fn new() -> Self {
        Self {
            lock_path: host_lock::default_lock_path(),
            environment: ActivationEnvironment::detect(),
        }
    }

    /// Builds a local deployer using `lock_path` for the target lock.
    pub fn with_lock_path(lock_path: impl Into<PathBuf>) -> Self {
        Self {
            lock_path: lock_path.into(),
            environment: ActivationEnvironment::detect(),
        }
    }

    fn acquire_activation_lock(&self, host: &str) -> Result<ActivationLock, NodError> {
        match host_lock::try_acquire_local(&self.lock_path) {
            Ok(guard) => Ok(ActivationLock::Held(guard)),
            Err(host_lock::LocalLockError::Busy) => Err(host_lock::host_busy_error(host)),
            Err(host_lock::LocalLockError::Io(_)) if !running_as_root() => {
                // A non-root process cannot create `/run/nod`; the activation
                // wrapper takes the lock as root for the duration of the
                // command and releases it before health verification.
                Ok(ActivationLock::Elevated)
            }
            Err(host_lock::LocalLockError::Io(error)) => Err(NodError::config(format!(
                "cannot acquire deployment lock {}: {error}",
                self.lock_path.display()
            ))),
        }
    }
}

impl Default for LocalDeployer {
    fn default() -> Self {
        Self::new()
    }
}

/// The shell script a privileged activation wrapper runs under `flock`: the
/// profile update and the switch stay inside one lock acquisition.
fn local_activation_script(switch_bin: &Path, action: &str, closure: &Path) -> String {
    let switch_invocation = format!(
        "{} {}",
        host_lock::shell_quote(&switch_bin.display().to_string()),
        host_lock::shell_word(action)
    );
    if matches!(action, "switch" | "boot") {
        format!(
            "nix-env -p /nix/var/nix/profiles/system --set {} && {}",
            host_lock::shell_quote(&closure.display().to_string()),
            switch_invocation
        )
    } else {
        switch_invocation
    }
}

/// Target-side activation status exposed through `exec.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalActivationStatus {
    /// `none`, `running`, `succeeded` or `failed`.
    pub state: String,
    /// Activation attempt id.
    #[serde(default)]
    pub activation_id: Option<String>,
    /// Host name.
    #[serde(default)]
    pub host: Option<String>,
    /// Target closure.
    #[serde(default)]
    pub closure: Option<String>,
    /// Activation action.
    #[serde(default)]
    pub action: Option<String>,
    /// Transient unit name.
    #[serde(default)]
    pub unit: Option<String>,
    /// Start time.
    #[serde(default)]
    pub started_at: Option<Timestamp>,
    /// Completion time when known.
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
    /// Recorded exit status.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Whether the activation failed on deployment lock contention.
    #[serde(default)]
    pub lock_busy: bool,
    /// Current `/run/current-system` target.
    #[serde(default)]
    pub current_closure: Option<String>,
    /// Current system profile target.
    #[serde(default)]
    pub profile_closure: Option<String>,
    /// Whether profile/current-system match the activation's target closure.
    pub consistent: bool,
    /// Human-readable detail.
    #[serde(default)]
    pub detail: Option<String>,
}

fn activation_record_consistent(
    record: &ActivationRecord,
    current: Option<&str>,
    profile: Option<&str>,
) -> bool {
    if record.generic {
        return true;
    }
    let profile_ok = profile == Some(record.closure.as_str());
    match record.action.as_str() {
        "switch" | "rollback" => {
            if is_real_nixos_closure(Path::new(&record.closure)) {
                profile_ok && current == Some(record.closure.as_str())
            } else {
                profile_ok
            }
        }
        "boot" => profile_ok,
        "test" => true,
        _ => true,
    }
}

impl LocalDeployer {
    /// Returns the durable local activation record and live link consistency.
    pub fn activation_snapshot(&self) -> Result<LocalActivationStatus, NodError> {
        let store = ActivationRecordStore::for_lock(&self.lock_path);
        let current = link_target_string(&self.environment.current_system_path);
        let profile = link_target_string(&self.environment.profile_path);
        let Some(record) = store.load()? else {
            return Ok(LocalActivationStatus {
                state: "none".to_string(),
                activation_id: None,
                host: None,
                closure: None,
                action: None,
                unit: None,
                started_at: None,
                finished_at: None,
                exit_code: None,
                lock_busy: false,
                current_closure: current,
                profile_closure: profile,
                consistent: false,
                detail: None,
            });
        };
        let status = store.status_of(&record);
        let consistent =
            activation_record_consistent(&record, current.as_deref(), profile.as_deref());
        Ok(LocalActivationStatus {
            state: status.state,
            activation_id: Some(status.activation_id),
            host: Some(status.host),
            closure: Some(status.closure),
            action: Some(status.action),
            unit: Some(status.unit),
            started_at: Some(status.started_at),
            finished_at: status.finished_at,
            exit_code: status.exit_code,
            lock_busy: status.lock_busy,
            current_closure: current,
            profile_closure: profile,
            consistent,
            detail: status.detail,
        })
    }

    /// Runs a fresh local health observation with `baseline = None`.
    ///
    /// Probes disabled -> `Unverified`; reboot required -> `PendingReboot`;
    /// otherwise the real probe verdict is returned (existing failures are
    /// `Degraded` because no pre-activation baseline survives a restart).
    async fn fresh_health_report(
        &self,
        host: &HostEntity,
        baseline: Option<&HealthSnapshot>,
        touched: &[String],
    ) -> DeploymentReport {
        use crate::health::probe;
        let health = if !probe::enabled(host) {
            HealthVerdict::Unverified {
                reason: "health checks are disabled for this host".to_string(),
            }
        } else if self.environment.reboot_required() {
            HealthVerdict::PendingReboot
        } else {
            match verify_local_health(
                host,
                baseline,
                touched,
                &self.lock_path,
                self.environment.probe_path.as_deref(),
            )
            .await
            {
                Ok(verdict) => verdict,
                Err(error) => HealthVerdict::Unverified {
                    reason: error.to_string(),
                },
            }
        };
        DeploymentReport { health }
    }

    async fn idempotent_report(&self, host: &HostEntity, _reason: &str) -> DeploymentReport {
        // Callers release the activation lock before resolving an already
        // applied activation; verification re-takes it non-blocking.
        self.fresh_health_report(host, None, &[]).await
    }

    fn record_success_is_active(
        &self,
        record: &ActivationRecord,
        closure_str: &str,
        action: &str,
    ) -> bool {
        if !record.matches(closure_str, action) {
            return false;
        }
        let current = link_target_string(&self.environment.current_system_path);
        let profile = link_target_string(&self.environment.profile_path);
        activation_record_consistent(record, current.as_deref(), profile.as_deref())
    }

    fn record_age(&self, record: &ActivationRecord) -> Option<Duration> {
        (domain_now() - record.started_at).to_std().ok()
    }

    async fn record_is_stale(
        &self,
        store: &ActivationRecordStore,
        record: &ActivationRecord,
    ) -> bool {
        if store.started(record) {
            return false;
        }
        if !self
            .record_age(record)
            .is_some_and(|age| age >= self.environment.stale_launch_grace)
        {
            return false;
        }
        self.unit_gone(&record.unit).await
    }

    async fn unit_gone(&self, unit: &str) -> bool {
        let Some(systemctl) = &self.environment.systemctl else {
            return false;
        };
        let output = Command::new(systemctl)
            .args([
                "show",
                "--property=LoadState",
                "--property=ActiveState",
                "--value",
                unit,
            ])
            .output()
            .await;
        let Ok(output) = output else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lower = format!("{stdout} {stderr}").to_ascii_lowercase();
        lower.contains("not-found")
            || lower.contains("could not be found")
            || lower.contains("not loaded")
            || stdout.split_whitespace().any(|value| value == "failed")
    }

    async fn wait_detached_activation(
        &self,
        store: &ActivationRecordStore,
        record: &ActivationRecord,
    ) -> Result<ActivationDone, NodError> {
        let deadline = Instant::now() + self.environment.activation_timeout;
        loop {
            if let Some(done) = store.read_done(record) {
                return Ok(done);
            }
            if store.started(record) && self.unit_gone(&record.unit).await {
                if self.activation_record_live_consistent(record) {
                    return Ok(ActivationDone {
                        exit_code: 0,
                        lock_busy: false,
                    });
                }
                return Err(NodError::local_activate(format!(
                    "activation unit {} ended without recording a result",
                    record.unit
                )));
            }
            if !store.started(record)
                && self
                    .record_age(record)
                    .is_some_and(|age| age >= self.environment.stale_launch_grace)
                && self.unit_gone(&record.unit).await
            {
                return Err(NodError::local_activate(format!(
                    "activation unit {} failed to start",
                    record.unit
                )));
            }
            if Instant::now() >= deadline {
                return Err(NodError::timeout(format!(
                    "activation of {} did not finish within {}s",
                    record.closure,
                    self.environment.activation_timeout.as_secs()
                )));
            }
            tokio::time::sleep(self.environment.poll_interval).await;
        }
    }

    fn activation_record_live_consistent(&self, record: &ActivationRecord) -> bool {
        let current = link_target_string(&self.environment.current_system_path);
        let profile = link_target_string(&self.environment.profile_path);
        activation_record_consistent(record, current.as_deref(), profile.as_deref())
    }

    async fn pin_profile(&self, closure: &Path) -> Result<(), NodError> {
        let program = self
            .environment
            .nix_env
            .clone()
            .unwrap_or_else(|| PathBuf::from("nix-env"));
        let output = Command::new(program)
            .arg("-p")
            .arg(&self.environment.profile_path)
            .arg("--set")
            .arg(closure)
            .output()
            .await;
        match output {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(NodError::local_activate(format!(
                "failed to update {} generation: {}",
                self.environment.profile_path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ))),
            Err(error) => Err(NodError::local_activate(format!(
                "failed to run nix-env for {}: {error}",
                self.environment.profile_path.display()
            ))),
        }
    }

    async fn live_state_already_active(
        &self,
        closure: &Path,
        closure_str: &str,
        action: &str,
        generic: bool,
        real_nixos: bool,
    ) -> Result<bool, NodError> {
        if generic {
            return Ok(false);
        }
        let profile = link_target_string(&self.environment.profile_path);
        let current = link_target_string(&self.environment.current_system_path);
        match action {
            "switch" => {
                let profile_ok = profile.as_deref() == Some(closure_str);
                let current_ok = current.as_deref() == Some(closure_str);
                if real_nixos {
                    if current_ok {
                        if !profile_ok {
                            self.pin_profile(closure).await?;
                        }
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                } else {
                    Ok(profile_ok)
                }
            }
            "boot" => Ok(profile.as_deref() == Some(closure_str)),
            "test" => Ok(false),
            _ => Ok(false),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_detached_activation(
        &self,
        host: &HostEntity,
        closure_str: &str,
        action: &str,
        store: &ActivationRecordStore,
        record: &ActivationRecord,
        done: ActivationDone,
        baseline: Option<HealthSnapshot>,
        resumed: bool,
        verbose: bool,
    ) -> Result<DeploymentReport, NodError> {
        let start = Instant::now();
        if done.lock_busy {
            let _ = store.clear();
            return Err(host_lock::host_busy_error(&host.name));
        }
        if done.exit_code != 0 {
            return Err(NodError::local_activate(format!(
                "activation of {} ({}) reported non-zero failure exit code {}",
                closure_str, action, done.exit_code
            )));
        }
        let current = link_target_string(&self.environment.current_system_path);
        let profile = link_target_string(&self.environment.profile_path);
        if !activation_record_consistent(record, current.as_deref(), profile.as_deref()) {
            let _ = store.clear();
            return Err(NodError::local_activate(format!(
                "activation of {closure_str} completed but profile/current-system state is inconsistent (profile={}, current-system={})",
                profile.as_deref().unwrap_or("missing"),
                current.as_deref().unwrap_or("missing")
            )));
        }
        let touched: Vec<String> = activation::touched_units(&store.captured_output(record))
            .into_iter()
            .collect();
        let health = if resumed {
            // No pre-activation baseline survives a caller/daemon restart;
            // observe the host freshly (problems become Degraded, not hidden
            // behind Unverified).
            self.fresh_health_report(host, None, &touched).await.health
        } else {
            self.fresh_health_report(host, baseline.as_ref(), &touched)
                .await
                .health
        };
        if verbose {
            tracing::debug!(
                host = %host.name,
                elapsed = ?start.elapsed(),
                "Activation finished"
            );
        }
        Ok(DeploymentReport { health })
    }

    async fn deploy_detached(
        &self,
        host: &HostEntity,
        closure: &Path,
        action: &str,
        generic_activation: bool,
        verbose: bool,
    ) -> Result<DeploymentReport, NodError> {
        let closure_str = canonical_string(closure);
        let real_nixos = !generic_activation && is_real_nixos_closure(closure);
        let store = ActivationRecordStore::for_lock(&self.lock_path);

        // First observe an existing record without taking the deployment lock:
        // a detached wrapper from a previous daemon can still own that lock.
        if let Some(record) = store.load()? {
            let status = store.status_of(&record);
            if status.state == "running" {
                if !self.record_is_stale(&store, &record).await {
                    tracing::info!(
                        host = %host.name,
                        unit = %record.unit,
                        "Waiting for in-flight detached activation"
                    );
                    let done = self.wait_detached_activation(&store, &record).await?;
                    if record.matches(&closure_str, action) {
                        return self
                            .finish_detached_activation(
                                host,
                                &closure_str,
                                action,
                                &store,
                                &record,
                                done,
                                None,
                                true,
                                verbose,
                            )
                            .await;
                    }
                } else {
                    store.clear()?;
                }
            } else if record.matches(&closure_str, action) {
                match status.state.as_str() {
                    "succeeded" => {
                        if self.record_success_is_active(&record, &closure_str, action) {
                            return Ok(self
                                .idempotent_report(
                                    host,
                                    "activation already completed for this closure",
                                )
                                .await);
                        }
                    }
                    "failed" => {
                        store.clear()?;
                        if status.lock_busy {
                            return Err(host_lock::host_busy_error(&host.name));
                        }
                        return Err(NodError::local_activate(format!(
                            "activation of {} ({}) failed with exit status {}",
                            closure_str,
                            action,
                            status.exit_code.unwrap_or(-1)
                        )));
                    }
                    _ => {}
                }
            }
        }

        let activation_lock = loop {
            let lock = self.acquire_activation_lock(&host.name)?;
            // Re-read under the lock: another caller may have started or
            // finished an activation while this process waited.
            let Some(record) = store.load()? else {
                break lock;
            };
            let status = store.status_of(&record);
            if status.state == "running" {
                if !self.record_is_stale(&store, &record).await {
                    drop(lock);
                    let done = self.wait_detached_activation(&store, &record).await?;
                    if record.matches(&closure_str, action) {
                        return self
                            .finish_detached_activation(
                                host,
                                &closure_str,
                                action,
                                &store,
                                &record,
                                done,
                                None,
                                true,
                                verbose,
                            )
                            .await;
                    }
                    continue;
                }
                store.clear()?;
                break lock;
            }
            if record.matches(&closure_str, action) {
                match status.state.as_str() {
                    "succeeded" => {
                        if self.record_success_is_active(&record, &closure_str, action) {
                            drop(lock);
                            return Ok(self
                                .idempotent_report(
                                    host,
                                    "activation already completed for this closure",
                                )
                                .await);
                        }
                    }
                    "failed" => {
                        store.clear()?;
                        drop(lock);
                        if status.lock_busy {
                            return Err(host_lock::host_busy_error(&host.name));
                        }
                        return Err(NodError::local_activate(format!(
                            "activation of {} ({}) failed with exit status {}",
                            closure_str,
                            action,
                            status.exit_code.unwrap_or(-1)
                        )));
                    }
                    _ => {}
                }
            }
            break lock;
        };
        if self
            .live_state_already_active(
                closure,
                &closure_str,
                action,
                generic_activation,
                real_nixos,
            )
            .await?
        {
            drop(activation_lock);
            return Ok(self
                .idempotent_report(host, "activation already applied for this closure")
                .await);
        }

        let baseline = snapshot_local(host, self.environment.probe_path.as_deref()).await;
        let previous_profile = link_target_string(&self.environment.profile_path);
        let mut record = store.new_record(
            &host.name,
            &closure_str,
            action,
            String::new(),
            true,
            generic_activation,
            previous_profile,
        );
        let host_token: String = sanitize_unit_name(&host.name).chars().take(48).collect();
        let short_id: String = record.activation_id.chars().take(12).collect();
        record.unit = format!("nod-activate-{host_token}-{short_id}");
        store.save(&record)?;

        let switch_bin = if generic_activation {
            resolve_activation_binary(closure, &host.name)?
        } else {
            closure.join("bin/switch-to-configuration")
        };
        let command = activation_record::activation_command(
            self.environment.nix_env.as_deref(),
            &self.environment.profile_path,
            &switch_bin,
            action,
            closure,
            generic_activation,
        );
        let flock = self
            .environment
            .flock
            .as_ref()
            .expect("detached activation requires flock");
        let script = activation_record::detached_wrapper_script(&DetachedWrapper {
            lock_path: &self.lock_path,
            started_path: Path::new(&record.started_path),
            done_path: Path::new(&record.done_path),
            stdout_path: Path::new(&record.stdout_path),
            stderr_path: Path::new(&record.stderr_path),
            flock_program: flock,
            lock_wait_secs: DETACHED_LOCK_WAIT_SECS,
            activation_command: &command,
        });
        let systemd_run = self
            .environment
            .systemd_run
            .as_ref()
            .expect("detached activation requires systemd-run");
        let sh = self
            .environment
            .sh
            .as_ref()
            .expect("detached activation requires sh");
        let output = launch_detached_unit(systemd_run, sh, &record.unit, &script).await;
        let spawn_ok = matches!(&output, Ok(output) if output.status.success());
        if !spawn_ok {
            let detail = match output {
                Ok(output) => format!(
                    "{} {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                Err(error) => error.to_string(),
            };
            store.clear()?;
            drop(activation_lock);
            tracing::warn!(
                host = %host.name,
                error = %detail,
                "detached activation launch failed; falling back to direct activation"
            );
            return self.deploy_direct(host, closure, action, verbose).await;
        }
        drop(activation_lock);
        let done = self.wait_detached_activation(&store, &record).await?;
        self.finish_detached_activation(
            host,
            &closure_str,
            action,
            &store,
            &record,
            done,
            baseline,
            false,
            verbose,
        )
        .await
    }

    async fn finish_detached_rollback(
        &self,
        host: &HostEntity,
        store: &ActivationRecordStore,
        record: &ActivationRecord,
        done: ActivationDone,
    ) -> Result<(), NodError> {
        if done.lock_busy {
            let _ = store.clear();
            return Err(host_lock::host_busy_error(&host.name));
        }
        if done.exit_code != 0 {
            return Err(NodError::rollback_failure(format!(
                "rollback to {} reported non-zero failure exit code {}",
                record.closure, done.exit_code
            )));
        }
        let current = link_target_string(&self.environment.current_system_path);
        let profile = link_target_string(&self.environment.profile_path);
        if !activation_record_consistent(record, current.as_deref(), profile.as_deref()) {
            let _ = store.clear();
            return Err(NodError::rollback_failure(format!(
                "rollback completed for {} but profile/current-system state is inconsistent (profile={}, current-system={})",
                record.closure,
                profile.as_deref().unwrap_or("missing"),
                current.as_deref().unwrap_or("missing")
            )));
        }
        Ok(())
    }

    async fn rollback_detached(&self, host: &HostEntity) -> Result<(), NodError> {
        let store = ActivationRecordStore::for_lock(&self.lock_path);
        if let Some(record) = store.load()? {
            let status = store.status_of(&record);
            if status.state == "running" {
                if !self.record_is_stale(&store, &record).await {
                    tracing::info!(
                        host = %host.name,
                        unit = %record.unit,
                        "Waiting for in-flight detached rollback"
                    );
                    let done = self.wait_detached_activation(&store, &record).await?;
                    if record.action == "rollback" {
                        return self
                            .finish_detached_rollback(host, &store, &record, done)
                            .await;
                    }
                } else {
                    store.clear()?;
                }
            } else if record.action == "rollback" {
                match status.state.as_str() {
                    "succeeded" => {
                        if self.activation_record_live_consistent(&record) {
                            return Ok(());
                        }
                    }
                    "failed" => {
                        store.clear()?;
                        if status.lock_busy {
                            return Err(host_lock::host_busy_error(&host.name));
                        }
                        return Err(NodError::rollback_failure(format!(
                            "rollback to {} failed with exit status {}",
                            record.closure,
                            status.exit_code.unwrap_or(-1)
                        )));
                    }
                    _ => {}
                }
            }
        }

        let activation_lock = loop {
            let lock = self.acquire_activation_lock(&host.name)?;
            let Some(record) = store.load()? else {
                break lock;
            };
            let status = store.status_of(&record);
            if status.state == "running" {
                if !self.record_is_stale(&store, &record).await {
                    drop(lock);
                    let done = self.wait_detached_activation(&store, &record).await?;
                    if record.action == "rollback" {
                        return self
                            .finish_detached_rollback(host, &store, &record, done)
                            .await;
                    }
                    continue;
                }
                store.clear()?;
                break lock;
            }
            if record.action == "rollback" {
                match status.state.as_str() {
                    "succeeded" => {
                        if self.activation_record_live_consistent(&record) {
                            drop(lock);
                            return Ok(());
                        }
                    }
                    "failed" => {
                        store.clear()?;
                        drop(lock);
                        if status.lock_busy {
                            return Err(host_lock::host_busy_error(&host.name));
                        }
                        return Err(NodError::rollback_failure(format!(
                            "rollback to {} failed with exit status {}",
                            record.closure,
                            status.exit_code.unwrap_or(-1)
                        )));
                    }
                    _ => {}
                }
            }
            break lock;
        };

        let target = crate::deployment::rollback::previous_generation(
            &self.environment.profile_path,
            Some(&self.environment.current_system_path),
        )?;
        let target_closure = PathBuf::from(&target.closure);
        let switch_bin = target_closure.join("bin/switch-to-configuration");
        if !switch_bin.exists() {
            drop(activation_lock);
            return Err(NodError::rollback_failure(format!(
                "previous generation {} has no switch-to-configuration executable",
                target_closure.display()
            )));
        }
        let previous_profile = link_target_string(&self.environment.profile_path);
        let mut record = store.new_record(
            &host.name,
            &target.closure,
            "rollback",
            String::new(),
            true,
            false,
            previous_profile,
        );
        let host_token: String = sanitize_unit_name(&host.name).chars().take(48).collect();
        let short_id: String = record.activation_id.chars().take(12).collect();
        record.unit = format!("nod-rollback-{host_token}-{short_id}");
        store.save(&record)?;
        let command = activation_record::activation_command(
            self.environment.nix_env.as_deref(),
            &self.environment.profile_path,
            &switch_bin,
            "switch",
            &target_closure,
            false,
        );
        let flock = self
            .environment
            .flock
            .as_ref()
            .expect("detached rollback requires flock");
        let script = activation_record::detached_wrapper_script(&DetachedWrapper {
            lock_path: &self.lock_path,
            started_path: Path::new(&record.started_path),
            done_path: Path::new(&record.done_path),
            stdout_path: Path::new(&record.stdout_path),
            stderr_path: Path::new(&record.stderr_path),
            flock_program: flock,
            lock_wait_secs: DETACHED_LOCK_WAIT_SECS,
            activation_command: &command,
        });
        let systemd_run = self
            .environment
            .systemd_run
            .as_ref()
            .expect("detached rollback requires systemd-run");
        let sh = self
            .environment
            .sh
            .as_ref()
            .expect("detached rollback requires sh");
        let output = launch_detached_unit(systemd_run, sh, &record.unit, &script).await;
        let spawn_ok = matches!(&output, Ok(output) if output.status.success());
        if !spawn_ok {
            let detail = match output {
                Ok(output) => format!(
                    "{} {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                Err(error) => error.to_string(),
            };
            store.clear()?;
            drop(activation_lock);
            return Err(NodError::rollback_failure(format!(
                "failed to launch detached rollback for generation {}: {detail}",
                target.generation
            )));
        }
        drop(activation_lock);
        let done = self.wait_detached_activation(&store, &record).await?;
        self.finish_detached_rollback(host, &store, &record, done)
            .await
    }

    async fn deploy_direct(
        &self,
        host: &HostEntity,
        closure: &Path,
        action: &str,
        verbose: bool,
    ) -> Result<DeploymentReport, NodError> {
        let start = Instant::now();
        tracing::info!(host = %host.name, "Activating configuration...");

        let generic_activation = !closure.join("bin/switch-to-configuration").exists();

        let root = running_as_root();
        let activation_lock = self.acquire_activation_lock(&host.name)?;

        // Observe the host as it is, before this activation can change it.
        // Best-effort: an unreadable baseline is a statement of ignorance, not
        // a reason to skip verification (ADR-029).
        let baseline = snapshot_local(host, self.environment.probe_path.as_deref()).await;

        let watched = if generic_activation {
            let activate_bin = resolve_activation_binary(closure, &host.name)?;
            match &activation_lock {
                ActivationLock::Held(_) => {
                    activation::watch(Command::new(&activate_bin).args([action])).await
                }
                ActivationLock::Elevated => {
                    let script = format!(
                        "{} {}",
                        host_lock::shell_quote(&activate_bin.display().to_string()),
                        host_lock::shell_word(action)
                    );
                    let wrapped = host_lock::wrap_local_command_with_lock(
                        &self.lock_path,
                        "sh",
                        &["-c", &script],
                    );
                    let mut command = privileged("sh", false);
                    command.args(["-c", &wrapped]);
                    activation::watch(&mut command).await
                }
            }
        } else {
            let switch_bin = closure.join("bin/switch-to-configuration");
            match &activation_lock {
                ActivationLock::Held(_) => {
                    // Register as new system generation for switch and boot (ADR-003, ADR-015).
                    // Without updating the profile link, bootloaders (like systemd-boot) cannot see
                    // the new generation and rebooting reverts to the old configuration.
                    if matches!(action, "switch" | "boot") {
                        let mut profile_cmd = privileged("nix-env", root);
                        let profile_status = profile_cmd
                            .args([
                                "-p",
                                "/nix/var/nix/profiles/system",
                                "--set",
                                closure.to_str().unwrap(),
                            ])
                            .status()
                            .await;

                        if profile_status.is_err() || !profile_status.unwrap().success() {
                            return Err(NodError::local_activate(
                                "failed to update /nix/var/nix/profiles/system generation",
                            ));
                        }
                    }

                    activate(host, &switch_bin, action, root).await
                }
                ActivationLock::Elevated => {
                    let script = local_activation_script(&switch_bin, action, closure);
                    let wrapped = host_lock::wrap_local_command_with_lock(
                        &self.lock_path,
                        "sh",
                        &["-c", &script],
                    );
                    let mut command = privileged("sh", false);
                    command.args(["-c", &wrapped]);
                    activation::watch(&mut command).await
                }
            }
        };

        let watched = match watched {
            Ok(watched) => watched,
            Err(_) => {
                return Err(NodError::local_activate(
                    "failed to launch activation executable",
                ))
            }
        };
        if !watched.status.success() {
            if host_lock::is_lock_busy_status(&watched.status) {
                return Err(host_lock::host_busy_error(&host.name));
            }
            return Err(NodError::local_activate(
                "activation reported non-zero failure exit code",
            ));
        }

        // Release the activation lock before health verification: verification
        // takes the same lock non-blocking and reports Unverified while a
        // concurrent deployment holds it.
        drop(activation_lock);

        let touched: Vec<String> = activation::touched_units(&watched.markers)
            .into_iter()
            .collect();

        let health = self
            .fresh_health_report(host, baseline.as_ref(), &touched)
            .await
            .health;

        if verbose {
            tracing::debug!(
                host = %host.name,
                elapsed = ?start.elapsed(),
                "Activation finished"
            );
        }
        Ok(DeploymentReport { health })
    }
}

#[async_trait]
impl DeployerPort for LocalDeployer {
    async fn check_reachability(&self, _host: &HostEntity) -> Result<bool, NodError> {
        // A local host is always reachable from the machine it runs on.
        Ok(true)
    }

    async fn current_closure(&self, _host: &HostEntity) -> Result<Option<PathBuf>, NodError> {
        // The live local closure is the `/run/current-system` link. Reading
        // the link so the store path is comparable to a fresh `nix build`
        // output (both resolve under `/nix/store/...`).
        let current = &self.environment.current_system_path;
        if !current.exists() {
            return Ok(None);
        }
        let resolved = std::fs::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
        Ok(Some(resolved))
    }

    async fn deploy_and_activate(
        &self,
        host: &HostEntity,
        closure: &Path,
        action: &str,
        verbose: bool,
    ) -> Result<DeploymentReport, NodError> {
        let generic_activation = !closure.join("bin/switch-to-configuration").exists();
        if self.environment.detached {
            return self
                .deploy_detached(host, closure, action, generic_activation, verbose)
                .await;
        }
        self.deploy_direct(host, closure, action, verbose).await
    }

    async fn observe_health(&self, host: &HostEntity) -> Result<HealthVerdict, NodError> {
        use crate::health::probe;

        if !probe::enabled(host) {
            return Ok(HealthVerdict::Unverified {
                reason: "health checks are disabled for this host".to_string(),
            });
        }
        verify_local_health(
            host,
            None,
            &[],
            &self.lock_path,
            self.environment.probe_path.as_deref(),
        )
        .await
    }

    async fn activation_status(&self) -> Result<Option<serde_json::Value>, NodError> {
        let snapshot = self.activation_snapshot()?;
        serde_json::to_value(snapshot).map(Some).map_err(|error| {
            NodError::internal(format!("cannot serialize activation status: {error}"))
        })
    }

    async fn activation_preview(
        &self,
        _host: &HostEntity,
        closure: &Path,
    ) -> Result<Option<String>, NodError> {
        Ok(activation::preview_units(closure).await)
    }

    async fn rollback(&self, host: &HostEntity) -> Result<(), NodError> {
        tracing::info!(
            host = %host.name,
            "Rolling back local host to previous generation..."
        );
        if self.environment.detached {
            return self.rollback_detached(host).await;
        }
        let activation_lock = self.acquire_activation_lock(&host.name)?;
        // Re-invoke the previous generation's switch directly. Asking
        // `nixos-rebuild --rollback` resolves `/etc/nixos` first and fails
        // before it rolls anything back (see `rollback::ROLLBACK_SCRIPT`).
        let script = crate::deployment::rollback::ROLLBACK_SCRIPT;
        let status = match &activation_lock {
            ActivationLock::Held(_) => Command::new("sh").arg("-c").arg(script).status().await,
            ActivationLock::Elevated => {
                let wrapped =
                    host_lock::wrap_local_command_with_lock(&self.lock_path, "sh", &["-c", script]);
                let mut command = privileged("sh", false);
                command.args(["-c", &wrapped]);
                command.status().await
            }
        };
        drop(activation_lock);
        let status = match status {
            Ok(status) => status,
            Err(_) => {
                return Err(NodError::rollback_failure(
                    "failed to launch the rollback script",
                ))
            }
        };
        if host_lock::is_lock_busy_status(&status) {
            return Err(host_lock::host_busy_error(&host.name));
        }
        if !status.success() {
            return Err(NodError::rollback_failure(
                "the rollback script reported failure",
            ));
        }
        let _ = ActivationRecordStore::for_lock(&self.lock_path).clear();
        Ok(())
    }

    async fn reboot(&self, host: &HostEntity) -> Result<(), NodError> {
        tracing::info!(host = %host.name, "Initiating local system reboot...");
        // The daemon commonly runs as root; use the resolved systemctl path
        // directly and fall back to sudo only for unprivileged callers.
        let program = self
            .environment
            .systemctl
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "systemctl".to_string());
        let status = privileged(&program, running_as_root())
            .arg("reboot")
            .status()
            .await;
        if status.is_err() || !status.unwrap().success() {
            return Err(NodError::deployment(format!(
                "failed to execute local reboot for {}",
                host.name
            )));
        }
        Ok(())
    }
}

/// Discovers the executable entrypoint inside an activation closure (ADR-026).
fn resolve_activation_binary(closure: &Path, name: &str) -> Result<PathBuf, NodError> {
    let bin_dir = closure.join("bin");

    // 1. Standard activate
    let activate = bin_dir.join("activate");
    if activate.exists() {
        return Ok(activate);
    }

    // 2. Standard switch-to-configuration
    let switch = bin_dir.join("switch-to-configuration");
    if switch.exists() {
        return Ok(switch);
    }

    // 3. Named binary: bin/<name>
    let by_name = bin_dir.join(name);
    if by_name.exists() {
        return Ok(by_name);
    }

    // 4. Prefixed binary: bin/activate-<name>
    let by_activate_name = bin_dir.join(format!("activate-{}", name));
    if by_activate_name.exists() {
        return Ok(by_activate_name);
    }

    // 5. If exactly one executable file exists in bin/
    if let Ok(entries) = std::fs::read_dir(&bin_dir) {
        let mut binaries = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                binaries.push(path);
            }
        }
        if binaries.len() == 1 {
            return Ok(binaries.pop().unwrap());
        }
    }

    // 6. Direct executable file
    if closure.is_file() {
        return Ok(closure.to_path_buf());
    }

    Err(NodError::local_activate(format!(
        "could not find activation executable in {} for target '{}'",
        closure.display(),
        name
    )))
}

use nod_domain::cache::{CachePushReport, StoreOptimizeReport};
use nod_domain::generation::{CopyOptions, CopyReport, GcOptions, GcReport, SystemGeneration};
use nod_domain::ports::store::StorePort;

/// Rejects SSH store/cache transports: remote closure transfer is the node
/// artifact data plane (`store.pull` / `store.serve` over Iroh), not SSH.
fn reject_ssh_store_uri(uri: &str) -> Result<(), NodError> {
    let lower = uri.to_ascii_lowercase();
    if lower.starts_with("ssh://")
        || lower.starts_with("git+ssh://")
        || lower.starts_with("sftp://")
    {
        return Err(NodError::config(
            "SSH store transports are removed; use store.pull/store.serve over Iroh or an HTTP binary cache",
        ));
    }
    Ok(())
}

#[async_trait]
impl StorePort for LocalDeployer {
    async fn list_generations(
        &self,
        _host: &HostEntity,
    ) -> Result<Vec<SystemGeneration>, NodError> {
        let output = Command::new("sh")
            .arg("-c")
            .arg("stat -c '%n %Y %N' /nix/var/nix/profiles/system* 2>/dev/null || true")
            .output()
            .await
            .map_err(|e| NodError::evaluation(format!("failed to stat system profiles: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_system_profiles_stat_output(&stdout))
    }

    async fn collect_garbage(
        &self,
        host: &HostEntity,
        options: &GcOptions,
    ) -> Result<GcReport, NodError> {
        let is_root = running_as_root();
        let mut cmd = if options.dry_run {
            Command::new("nix-collect-garbage")
        } else {
            privileged("nix-collect-garbage", is_root)
        };

        if let Some(keep) = options.keep {
            if !options.dry_run {
                let mut env_cmd = privileged("nix-env", is_root);
                let _ = env_cmd
                    .args([
                        "-p",
                        "/nix/var/nix/profiles/system",
                        "--delete-generations",
                        &format!("+{keep}"),
                    ])
                    .output()
                    .await;
            }
        } else if let Some(ref older_than) = options.older_than {
            cmd.args(["--delete-older-than", older_than]);
        } else if !options.dry_run {
            cmd.arg("-d");
        }

        if options.dry_run {
            cmd.arg("--dry-run");
        }

        let output = cmd.output().await.map_err(|e| {
            NodError::deployment(format!("failed to execute nix-collect-garbage: {e}"))
        })?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let success = output.status.success();
        let output_summary = if success {
            stdout.lines().last().unwrap_or("done").trim().to_string()
        } else {
            stderr.trim().to_string()
        };

        Ok(GcReport {
            host_name: host.name.clone(),
            success,
            output_summary,
        })
    }

    async fn copy_closure(
        &self,
        host: &HostEntity,
        closure: &Path,
        options: &CopyOptions,
    ) -> Result<CopyReport, NodError> {
        if let Some(to) = &options.to {
            reject_ssh_store_uri(to)?;
        }
        if let Some(from) = &options.from {
            reject_ssh_store_uri(from)?;
        }
        let mut cmd = Command::new("nix");
        cmd.arg("copy");
        if let Some(ref to) = options.to {
            cmd.args(["--to", to]);
        }
        if let Some(ref from) = options.from {
            cmd.args(["--from", from]);
        }
        cmd.arg(closure.to_str().unwrap_or(""));

        let output = cmd
            .output()
            .await
            .map_err(|e| NodError::deployment(format!("failed to execute nix copy: {e}")))?;

        let success = output.status.success();
        Ok(CopyReport {
            host_name: host.name.clone(),
            closure_path: closure.to_path_buf(),
            success,
        })
    }

    async fn optimize_store(&self, host: &HostEntity) -> Result<StoreOptimizeReport, NodError> {
        let output = Command::new("nix-store").arg("--optimise").output().await;

        match output {
            Ok(out) if out.status.success() => Ok(StoreOptimizeReport {
                host_name: host.name.clone(),
                ok: true,
                freed_bytes: None,
                error: None,
            }),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Ok(StoreOptimizeReport {
                    host_name: host.name.clone(),
                    ok: false,
                    freed_bytes: None,
                    error: Some(stderr),
                })
            }
            Err(e) => Ok(StoreOptimizeReport {
                host_name: host.name.clone(),
                ok: false,
                freed_bytes: None,
                error: Some(format!("failed to launch nix-store --optimise: {e}")),
            }),
        }
    }

    async fn push_cache(
        &self,
        host: &HostEntity,
        closure: &Path,
        cache_uri: &str,
    ) -> Result<CachePushReport, NodError> {
        reject_ssh_store_uri(cache_uri)?;
        let output = Command::new("nix")
            .args(["copy", "--to", cache_uri, &closure.to_string_lossy()])
            .output()
            .await;

        match output {
            Ok(out) if out.status.success() => Ok(CachePushReport {
                host_name: host.name.clone(),
                closure_path: closure.to_path_buf(),
                cache_uri: cache_uri.to_string(),
                ok: true,
                error: None,
            }),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Ok(CachePushReport {
                    host_name: host.name.clone(),
                    closure_path: closure.to_path_buf(),
                    cache_uri: cache_uri.to_string(),
                    ok: false,
                    error: Some(stderr),
                })
            }
            Err(e) => Ok(CachePushReport {
                host_name: host.name.clone(),
                closure_path: closure.to_path_buf(),
                cache_uri: cache_uri.to_string(),
                ok: false,
                error: Some(format!("failed to launch nix copy: {e}")),
            }),
        }
    }
}

/// Parses the output of `stat -c "%n %Y %N" /nix/var/nix/profiles/system*` into structured generations.
pub fn parse_system_profiles_stat_output(output: &str) -> Vec<SystemGeneration> {
    let mut current_gen = None;

    // Pass 1: extract active generation from `/nix/var/nix/profiles/system` symlink target
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("/nix/var/nix/profiles/system ") {
            if let Some(idx) = trimmed.find("system-") {
                let rest = &trimmed[idx + 7..];
                if let Some(end) = rest.find("-link") {
                    if let Ok(gen_num) = rest[..end].parse::<u32>() {
                        current_gen = Some(gen_num);
                    }
                }
            }
        }
    }

    // Pass 2: parse each `system-<N>-link`
    let mut generations = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("/nix/var/nix/profiles/system-") {
            continue;
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }

        let path_part = parts[0];
        let gen_str = path_part
            .trim_start_matches("/nix/var/nix/profiles/system-")
            .trim_end_matches("-link");
        let generation = match gen_str.parse::<u32>() {
            Ok(g) => g,
            Err(_) => continue,
        };

        let created_at = parts[1].parse::<u64>().ok();

        let target_part = if let Some(idx) = trimmed.find("->") {
            trimmed[idx + 2..]
                .trim()
                .trim_matches('\'')
                .trim_matches('"')
        } else {
            ""
        };

        if target_part.is_empty() {
            continue;
        }

        let is_current = current_gen == Some(generation);

        generations.push(SystemGeneration {
            generation,
            is_current,
            created_at,
            closure_path: PathBuf::from(target_part),
        });
    }

    generations.sort_by_key(|g| std::cmp::Reverse(g.generation));
    generations
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_STAT_OUTPUT: &str = "\
/nix/var/nix/profiles/system 1787560497 '/nix/var/nix/profiles/system' -> 'system-120-link'
/nix/var/nix/profiles/system-119-link 1787559159 '/nix/var/nix/profiles/system-119-link' -> '/nix/store/r98640x8xsmgga8y8bc39xw4dk5lxg8z-nixos-system-yorke'
/nix/var/nix/profiles/system-120-link 1787560497 '/nix/var/nix/profiles/system-120-link' -> '/nix/store/8rc43cvqzvg01jj10lv2x0h6kwhly52y-nixos-system-yorke'";

    #[test]
    fn parse_system_profiles_stat_output_extracts_generations() {
        let gens = parse_system_profiles_stat_output(SAMPLE_STAT_OUTPUT);
        assert_eq!(gens.len(), 2);

        assert_eq!(gens[0].generation, 120);
        assert!(gens[0].is_current);
        assert_eq!(gens[0].created_at, Some(1787560497));
        assert_eq!(
            gens[0].closure_path,
            PathBuf::from("/nix/store/8rc43cvqzvg01jj10lv2x0h6kwhly52y-nixos-system-yorke")
        );

        assert_eq!(gens[1].generation, 119);
        assert!(!gens[1].is_current);
    }

    #[test]
    fn activation_script_quotes_paths_and_pins_the_profile() {
        let script = local_activation_script(
            Path::new("/nix/store/my system/bin/switch-to-configuration"),
            "switch",
            Path::new("/nix/store/my system"),
        );
        assert!(
            script.contains("nix-env -p /nix/var/nix/profiles/system --set '/nix/store/my system'")
        );
        assert!(script.contains("'/nix/store/my system/bin/switch-to-configuration' switch"));
    }

    #[tokio::test]
    async fn deploy_and_activate_fails_busy_when_the_target_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("deploy.lock");
        let _held = host_lock::try_acquire_local(&lock_path).expect("lock held");
        let deployer = LocalDeployer::with_lock_path(&lock_path);
        let host = HostEntity::new("jello", "jello-machine", true);
        let error = deployer
            .deploy_and_activate(&host, Path::new("/nonexistent"), "switch", false)
            .await
            .unwrap_err();
        assert!(matches!(error, NodError::Busy { .. }));
        let api: nod_application::contract::ApiError = error.into();
        assert_eq!(api.body.code, "host.busy");
        assert_eq!(api.exit_code(), 4);
    }

    #[tokio::test]
    async fn health_observation_is_unverified_while_the_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("deploy.lock");
        let _held = host_lock::try_acquire_local(&lock_path).expect("lock held");
        let deployer = LocalDeployer::with_lock_path(&lock_path);
        let host = HostEntity::new("jello", "jello-machine", true);
        let verdict = deployer.observe_health(&host).await.unwrap();
        assert_eq!(
            verdict,
            HealthVerdict::Unverified {
                reason: "deployment in progress".to_string()
            }
        );
    }

    #[tokio::test]
    async fn rollback_fails_busy_when_the_target_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("deploy.lock");
        let _held = host_lock::try_acquire_local(&lock_path).expect("lock held");
        let deployer = LocalDeployer::with_lock_path(&lock_path);
        let host = HostEntity::new("jello", "jello-machine", true);
        let error = deployer.rollback(&host).await.unwrap_err();
        assert!(matches!(error, NodError::Busy { .. }));
    }

    #[test]
    fn heuristics() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LocalDeployer>();
    }

    #[tokio::test]
    async fn local_reachability_is_always_available() {
        let deployer = LocalDeployer::new();
        let host = HostEntity::new("jello", "jello-machine", true);
        let is_up = deployer.check_reachability(&host).await.unwrap();
        assert!(is_up);
    }

    #[test]
    fn ssh_store_uris_are_rejected() {
        for uri in [
            "ssh://host/store",
            "ssh://user@host",
            "sftp://host/store",
            "git+ssh://host/repo",
        ] {
            assert!(reject_ssh_store_uri(uri).is_err(), "uri: {uri}");
        }
        assert!(reject_ssh_store_uri("https://cache.example.org").is_ok());
        assert!(reject_ssh_store_uri("s3://bucket/cache").is_ok());
    }

    #[test]
    fn root_commands_do_not_go_through_sudo() {
        let direct = privileged("nix-env", true)
            .as_std()
            .get_program()
            .to_string_lossy()
            .to_string();
        assert_eq!(direct, "nix-env");

        let elevated = privileged("nix-env", false);
        let elevated = elevated.as_std();
        assert_eq!(elevated.get_program().to_string_lossy(), "sudo");
        assert_eq!(
            elevated
                .get_args()
                .next()
                .map(|a| a.to_string_lossy().to_string()),
            Some("nix-env".to_string())
        );
    }

    #[test]
    fn unit_names_are_sanitized_for_systemd() {
        assert_eq!(sanitize_unit_name("cld-ops-01"), "cld-ops-01");
        assert_eq!(sanitize_unit_name("host.example"), "host-example");
        assert_eq!(sanitize_unit_name("möbius"), "m-bius");
    }

    fn write_executable(path: &Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn test_host(name: &str) -> HostEntity {
        let mut host = HostEntity::new(name, "local", true);
        host.nod_config.health_checks.enable = Some(false);
        host
    }

    fn fake_nix_env(dir: &Path, log: &Path) -> PathBuf {
        let path = dir.join("fake-nix-env");
        let script = format!(
            r#"#!/bin/sh
set -eu
if [ "$1" = "-p" ] && [ "$3" = "--set" ]; then
  printf '%s\n' "$4" >> {log}
  profile="$2"
  parent=$(dirname "$profile")
  max=0
  for entry in "$parent"/system-*-link; do
    [ -e "$entry" ] || continue
    name=${{entry##*/}}
    number=${{name#system-}}
    number=${{number%-link}}
    case "$number" in
      ''|*[!0-9]*) ;;
      *) if [ "$number" -gt "$max" ]; then max=$number; fi ;;
    esac
  done
  next=$((max + 1))
  ln -sfn "$4" "$parent/system-$next-link"
  ln -sfn "system-$next-link" "$profile"
  exit 0
fi
exit 1
"#,
            log = host_lock::shell_quote(&log.display().to_string())
        );
        write_executable(&path, &script);
        path
    }

    fn fake_systemd_run(dir: &Path, unit_log: &Path) -> PathBuf {
        let path = dir.join("fake-systemd-run");
        let script = format!(
            "#!/bin/sh\nset -eu\nunit=\"\"\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    --unit) unit=\"$2\"; shift 2;;\n    --quiet|--collect|--no-block|--property=*|--setenv=*) shift;;\n    --) shift; break;;\n    *) break;;\n  esac\ndone\nprintf '%s\\n' \"$unit\" >> {log}\n\"$@\" </dev/null >/dev/null 2>&1 &\nexit 0\n",
            log = host_lock::shell_quote(&unit_log.display().to_string())
        );
        write_executable(&path, &script);
        path
    }

    #[tokio::test]
    async fn detached_unit_launch_preserves_daemon_path_environment() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("args.log");
        let fake = temp.path().join("fake-systemd-run");
        write_executable(
            &fake,
            &format!(
                "#!/bin/sh\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >> {}; done\nexit 0\n",
                host_lock::shell_quote(&log.display().to_string())
            ),
        );
        let output = launch_detached_unit(&fake, Path::new("/bin/sh"), "nod-activate-test", "true")
            .await
            .unwrap();
        assert!(output.status.success());
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.lines().any(|line| line.starts_with("--setenv=PATH=")));
        assert!(args.contains("--unit\nnod-activate-test\n"));
    }

    fn probe_path(dir: &Path, systemctl_body: &str) -> std::ffi::OsString {
        write_executable(&dir.join("systemctl"), systemctl_body);
        let mut paths = vec![dir.to_path_buf()];
        if let Some(base) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&base));
        }
        std::env::join_paths(paths).unwrap()
    }

    fn test_flock(dir: &Path) -> PathBuf {
        if let Some(path) = resolve_program("flock") {
            return path;
        }
        let path = dir.join("fake-flock");
        write_executable(&path, "#!/bin/sh\nexit 0\n");
        path
    }

    fn make_closure(dir: &Path, name: &str, body: &str, nixos_marker: bool) -> PathBuf {
        let closure = dir.join(name);
        std::fs::create_dir_all(closure.join("bin")).unwrap();
        if nixos_marker {
            std::fs::write(closure.join("nixos-version"), "test\n").unwrap();
        }
        write_executable(
            &closure.join("bin/switch-to-configuration"),
            &format!("#!/bin/sh\nset -eu\n{body}\n"),
        );
        closure
    }

    fn detached_environment(
        dir: &Path,
        profile_path: &Path,
        current_path: &Path,
        nix_env: &Path,
        systemd_run: &Path,
        _unit_log: &Path,
    ) -> ActivationEnvironment {
        ActivationEnvironment {
            profile_path: profile_path.to_path_buf(),
            current_system_path: current_path.to_path_buf(),
            systemd_run: Some(systemd_run.to_path_buf()),
            systemctl: None,
            sh: Some(PathBuf::from("/bin/sh")),
            nix_env: Some(nix_env.to_path_buf()),
            flock: Some(test_flock(dir)),
            detached: true,
            activation_timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(10),
            stale_launch_grace: Duration::from_millis(100),
            probe_path: None,
            reboot_required_path: dir.join("reboot-required"),
        }
    }

    #[tokio::test]
    async fn detached_activation_survives_caller_abort_and_resumes_without_double_activation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let profile_path = root.join("profile-system");
        let current_path = root.join("current-system");
        let lock_path = root.join("run-nod/deploy.lock");
        let activation_log = root.join("activations.log");
        let nix_env_log = root.join("nix-env.log");
        let unit_log = root.join("units.log");
        let gate = root.join("release-gate");

        let old_closure = make_closure(&root, "old-closure", "exit 0", true);
        let new_closure_path = root.join("new-closure");
        let body = format!(
            "while [ ! -f {gate} ]; do sleep 0.01; done\nprintf 'switch\\n' >> {log}\nln -sfn {new} {current}",
            gate = host_lock::shell_quote(&gate.display().to_string()),
            log = host_lock::shell_quote(&activation_log.display().to_string()),
            new = host_lock::shell_quote(&new_closure_path.display().to_string()),
            current = host_lock::shell_quote(&current_path.display().to_string()),
        );
        let new_closure = make_closure(&root, "new-closure", &body, true);
        std::os::unix::fs::symlink(&old_closure, &profile_path).unwrap();
        std::os::unix::fs::symlink(&old_closure, &current_path).unwrap();
        let nix_env = fake_nix_env(&root, &nix_env_log);
        let systemd_run = fake_systemd_run(&root, &unit_log);
        let mut environment = detached_environment(
            &root,
            &profile_path,
            &current_path,
            &nix_env,
            &systemd_run,
            &unit_log,
        );
        environment.probe_path = Some(probe_path(&root, "#!/bin/sh\nexit 0\n"));
        let mut host = test_host("self-host");
        host.nod_config.health_checks.enable = Some(true);
        let store = ActivationRecordStore::for_lock(&lock_path);

        let lock_for_task = lock_path.clone();
        let env_for_task = environment.clone();
        let host_for_task = host.clone();
        let closure_for_task = new_closure.clone();
        let first = tokio::spawn(async move {
            let mut deployer = LocalDeployer::with_lock_path(lock_for_task);
            deployer.environment = env_for_task;
            deployer
                .deploy_and_activate(&host_for_task, &closure_for_task, "switch", false)
                .await
        });

        // Wait until the detached wrapper has started and is waiting on the gate.
        let deadline = Instant::now() + Duration::from_secs(5);
        let record = loop {
            if let Some(record) = store.load().unwrap() {
                if Path::new(&record.started_path).exists() {
                    break record;
                }
            }
            assert!(
                Instant::now() < deadline,
                "detached activation did not start in time"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        // Dropping the future models the daemon being stopped by the switch.
        first.abort();
        let _ = first.await;
        assert!(store.read_done(&record).is_none());

        let lock_second = lock_path.clone();
        let env_second = environment.clone();
        let host_second = host.clone();
        let closure_second = new_closure.clone();
        let second = tokio::spawn(async move {
            let mut deployer = LocalDeployer::with_lock_path(lock_second);
            deployer.environment = env_second;
            deployer
                .deploy_and_activate(&host_second, &closure_second, "switch", false)
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !second.is_finished(),
            "second caller must wait for the running activation"
        );
        assert!(!activation_log.exists());

        std::fs::write(&gate, "go\n").unwrap();
        let report = tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .expect("resumed caller timed out")
            .unwrap()
            .unwrap();
        assert_eq!(
            report.health,
            HealthVerdict::Healthy,
            "resumed activation must run fresh health probes instead of returning Unverified"
        );
        let new_closure_canonical = std::fs::canonicalize(&new_closure).unwrap();
        assert_eq!(
            std::fs::canonicalize(&profile_path).unwrap(),
            new_closure_canonical
        );
        assert_eq!(
            std::fs::canonicalize(&current_path).unwrap(),
            new_closure_canonical
        );
        let activations = std::fs::read_to_string(&activation_log).unwrap();
        assert_eq!(activations.lines().count(), 1);
        assert_eq!(
            store.status_of(&store.load().unwrap().unwrap()).state,
            "succeeded"
        );

        // A later call for the same closure is idempotent and does not switch again.
        let mut deployer = LocalDeployer::with_lock_path(&lock_path);
        deployer.environment = environment.clone();
        let idempotent = deployer
            .deploy_and_activate(&host, &new_closure, "switch", false)
            .await
            .unwrap();
        assert_eq!(idempotent.health, HealthVerdict::Healthy);
        assert_eq!(
            std::fs::read_to_string(&activation_log)
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn detached_idempotent_activation_probes_fresh_health_reboot_and_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let profile_path = root.join("profile-system");
        let current_path = root.join("current-system");
        let lock_path = root.join("run-nod/deploy.lock");
        let activation_log = root.join("activations.log");
        let nix_env_log = root.join("nix-env.log");
        let unit_log = root.join("units.log");
        let old_closure = make_closure(&root, "old-closure", "exit 0", true);
        let new_closure_path = root.join("new-closure");
        let body = format!(
            "printf 'switch\n' >> {log}\nln -sfn {new} {current}",
            log = host_lock::shell_quote(&activation_log.display().to_string()),
            new = host_lock::shell_quote(&new_closure_path.display().to_string()),
            current = host_lock::shell_quote(&current_path.display().to_string()),
        );
        let new_closure = make_closure(&root, "new-closure", &body, true);
        std::os::unix::fs::symlink(&old_closure, &profile_path).unwrap();
        std::os::unix::fs::symlink(&old_closure, &current_path).unwrap();
        let nix_env = fake_nix_env(&root, &nix_env_log);
        let systemd_run = fake_systemd_run(&root, &unit_log);
        let mut environment = detached_environment(
            &root,
            &profile_path,
            &current_path,
            &nix_env,
            &systemd_run,
            &unit_log,
        );
        environment.probe_path = Some(probe_path(&root, "#!/bin/sh\nexit 0\n"));
        let mut deployer = LocalDeployer::with_lock_path(&lock_path);
        deployer.environment = environment.clone();
        let mut host = test_host("self-host");
        host.nod_config.health_checks.enable = Some(true);

        let first = deployer
            .deploy_and_activate(&host, &new_closure, "switch", false)
            .await
            .unwrap();
        assert_eq!(first.health, HealthVerdict::Healthy);
        let activation_count = || {
            std::fs::read_to_string(&activation_log)
                .map(|log| log.lines().count())
                .unwrap_or(0)
        };
        assert_eq!(activation_count(), 1);

        let idempotent = deployer
            .deploy_and_activate(&host, &new_closure, "switch", false)
            .await
            .unwrap();
        assert_eq!(idempotent.health, HealthVerdict::Healthy);
        assert_eq!(
            activation_count(),
            1,
            "idempotent replay must not switch again"
        );

        write_executable(
            &root.join("systemctl"),
            "#!/bin/sh\nif [ \"$1\" = \"--failed\" ]; then echo failed.service; fi\n",
        );
        let degraded = deployer
            .deploy_and_activate(&host, &new_closure, "switch", false)
            .await
            .unwrap();
        match degraded.health {
            HealthVerdict::Degraded { problems } => {
                assert!(
                    problems
                        .iter()
                        .any(|problem| problem.contains("failed.service")),
                    "{problems:?}"
                );
            }
            other => panic!("expected fresh Degraded verdict, got {other:?}"),
        }
        assert_eq!(activation_count(), 1);

        std::fs::write(&environment.reboot_required_path, "reboot\n").unwrap();
        let reboot = deployer
            .deploy_and_activate(&host, &new_closure, "switch", false)
            .await
            .unwrap();
        assert_eq!(reboot.health, HealthVerdict::PendingReboot);
        std::fs::remove_file(&environment.reboot_required_path).unwrap();

        host.nod_config.health_checks.enable = Some(false);
        let disabled = deployer
            .deploy_and_activate(&host, &new_closure, "switch", false)
            .await
            .unwrap();
        assert!(matches!(disabled.health, HealthVerdict::Unverified { .. }));
    }

    #[tokio::test]
    async fn detached_switch_failure_is_reported_as_an_activation_error() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let profile_path = root.join("profile-system");
        let current_path = root.join("current-system");
        let lock_path = root.join("run-nod/deploy.lock");
        let activation_log = root.join("activations.log");
        let nix_env_log = root.join("nix-env.log");
        let unit_log = root.join("units.log");
        let old_closure_path = root.join("old-closure");
        let old_body = format!(
            "printf '%s switch\\n' '{}' >> {}\nln -sfn '{}' '{}'",
            old_closure_path.display(),
            host_lock::shell_quote(&activation_log.display().to_string()),
            old_closure_path.display(),
            host_lock::shell_quote(&current_path.display().to_string()),
        );
        let old_closure = make_closure(&root, "old-closure", &old_body, true);
        let failed_closure = make_closure(
            &root,
            "failed-closure",
            &format!(
                "printf 'failed\\n' >> {log}\nexit 42",
                log = host_lock::shell_quote(&activation_log.display().to_string())
            ),
            true,
        );
        std::os::unix::fs::symlink(&old_closure, root.join("system-1-link")).unwrap();
        std::os::unix::fs::symlink("system-1-link", &profile_path).unwrap();
        std::os::unix::fs::symlink(&old_closure, &current_path).unwrap();
        let nix_env = fake_nix_env(&root, &nix_env_log);
        let systemd_run = fake_systemd_run(&root, &unit_log);
        let mut deployer = LocalDeployer::with_lock_path(&lock_path);
        deployer.environment = detached_environment(
            &root,
            &profile_path,
            &current_path,
            &nix_env,
            &systemd_run,
            &unit_log,
        );
        let host = test_host("self-host");
        let error = deployer
            .deploy_and_activate(&host, &failed_closure, "switch", false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Deployment { ref detail } if detail.contains("exit code 42")),
            "{error:?}"
        );
        let store = ActivationRecordStore::for_lock(&lock_path);
        let status = store.status_of(&store.load().unwrap().unwrap());
        assert_eq!(status.state, "failed");
        assert_eq!(status.exit_code, Some(42));
        // The failed switch leaves the profile advanced to the failed closure
        // while /run/current-system still runs the previous generation; the
        // explicit rollback settles both links back to the previous generation.
        assert_eq!(
            std::fs::canonicalize(&profile_path).unwrap(),
            std::fs::canonicalize(&failed_closure).unwrap()
        );
        deployer.rollback(&host).await.unwrap();
        let old_canonical = std::fs::canonicalize(&old_closure).unwrap();
        assert_eq!(std::fs::canonicalize(&profile_path).unwrap(), old_canonical);
        assert_eq!(std::fs::canonicalize(&current_path).unwrap(), old_canonical);
        let log = std::fs::read_to_string(&activation_log).unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");
        assert!(log.lines().any(|line| line.contains("failed")));
        assert!(log
            .lines()
            .any(|line| line.contains("switch") && !line.contains("failed")));
    }

    #[tokio::test]
    async fn detached_success_requires_profile_and_current_system_consistency() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let profile_path = root.join("profile-system");
        let current_path = root.join("current-system");
        let lock_path = root.join("run-nod/deploy.lock");
        let nix_env_log = root.join("nix-env.log");
        let unit_log = root.join("units.log");
        let old_closure = make_closure(&root, "old-closure", "exit 0", true);
        // Exits zero but leaves /run/current-system on the old closure.
        let liar_closure = make_closure(&root, "liar-closure", "exit 0", true);
        std::os::unix::fs::symlink(&old_closure, &profile_path).unwrap();
        std::os::unix::fs::symlink(&old_closure, &current_path).unwrap();
        let nix_env = fake_nix_env(&root, &nix_env_log);
        let systemd_run = fake_systemd_run(&root, &unit_log);
        let mut deployer = LocalDeployer::with_lock_path(&lock_path);
        deployer.environment = detached_environment(
            &root,
            &profile_path,
            &current_path,
            &nix_env,
            &systemd_run,
            &unit_log,
        );
        let host = test_host("self-host");
        let error = deployer
            .deploy_and_activate(&host, &liar_closure, "switch", false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Deployment { ref detail } if detail.contains("inconsistent")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn detached_resume_repairs_profile_when_current_already_matches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let profile_path = root.join("profile-system");
        let current_path = root.join("current-system");
        let lock_path = root.join("run-nod/deploy.lock");
        let activation_log = root.join("activations.log");
        let nix_env_log = root.join("nix-env.log");
        let unit_log = root.join("units.log");
        let old_closure = make_closure(&root, "old-closure", "exit 0", true);
        let new_closure = make_closure(&root, "new-closure", "exit 0", true);
        std::os::unix::fs::symlink(&old_closure, &profile_path).unwrap();
        std::os::unix::fs::symlink(&new_closure, &current_path).unwrap();
        let nix_env = fake_nix_env(&root, &nix_env_log);
        let systemd_run = fake_systemd_run(&root, &unit_log);
        let mut deployer = LocalDeployer::with_lock_path(&lock_path);
        deployer.environment = detached_environment(
            &root,
            &profile_path,
            &current_path,
            &nix_env,
            &systemd_run,
            &unit_log,
        );
        let host = test_host("self-host");
        deployer
            .deploy_and_activate(&host, &new_closure, "switch", false)
            .await
            .unwrap();
        let new_closure_canonical = std::fs::canonicalize(&new_closure).unwrap();
        assert_eq!(
            std::fs::canonicalize(&profile_path).unwrap(),
            new_closure_canonical
        );
        assert_eq!(
            std::fs::canonicalize(&current_path).unwrap(),
            new_closure_canonical
        );
        assert!(!activation_log.exists());
        assert!(std::fs::read_to_string(&nix_env_log)
            .unwrap()
            .contains(&new_closure.display().to_string()));
    }

    #[tokio::test]
    async fn detached_rollback_switches_previous_generation_and_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let profile_path = root.join("profile-system");
        let current_path = root.join("current-system");
        let lock_path = root.join("run-nod/deploy.lock");
        let activation_log = root.join("activations.log");
        let nix_env_log = root.join("nix-env.log");
        let unit_log = root.join("units.log");
        let old_closure_path = root.join("old-closure");
        let old_body = format!(
            "printf '%s switch\\n' '{}' >> {}\nln -sfn '{}' '{}'",
            old_closure_path.display(),
            host_lock::shell_quote(&activation_log.display().to_string()),
            old_closure_path.display(),
            host_lock::shell_quote(&current_path.display().to_string()),
        );
        let old_closure = make_closure(&root, "old-closure", &old_body, true);
        let new_closure = make_closure(&root, "new-closure", "exit 0", true);
        std::os::unix::fs::symlink(&old_closure, root.join("system-1-link")).unwrap();
        std::os::unix::fs::symlink(&new_closure, root.join("system-2-link")).unwrap();
        std::os::unix::fs::symlink("system-2-link", &profile_path).unwrap();
        std::os::unix::fs::symlink(&new_closure, &current_path).unwrap();
        let nix_env = fake_nix_env(&root, &nix_env_log);
        let systemd_run = fake_systemd_run(&root, &unit_log);
        let mut deployer = LocalDeployer::with_lock_path(&lock_path);
        deployer.environment = detached_environment(
            &root,
            &profile_path,
            &current_path,
            &nix_env,
            &systemd_run,
            &unit_log,
        );
        let host = test_host("self-host");
        deployer.rollback(&host).await.unwrap();
        let old_canonical = std::fs::canonicalize(&old_closure).unwrap();
        assert_eq!(std::fs::canonicalize(&profile_path).unwrap(), old_canonical);
        assert_eq!(std::fs::canonicalize(&current_path).unwrap(), old_canonical);
        let log = std::fs::read_to_string(&activation_log).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains(&old_closure.display().to_string()));
        let store = ActivationRecordStore::for_lock(&lock_path);
        let record = store.load().unwrap().unwrap();
        assert_eq!(record.action, "rollback");
        assert_eq!(store.status_of(&record).state, "succeeded");

        // A replayed rollback for the same converged state is a no-op.
        deployer.rollback(&host).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&activation_log)
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
