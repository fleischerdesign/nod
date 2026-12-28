//! Durable local activation records and detached activation scripts.
//!
//! Activating the host that runs the daemon stops or restarts the daemon
//! itself when the system closure changes. The activation therefore must not
//! depend on the lifetime of the calling process: a detached transient systemd
//! unit owns the deployment lock, runs the switch and records its exit status
//! in a durable file. The daemon (or a fresh daemon after its own restart) can
//! then observe the true outcome and reconcile it with the live
//! `/run/current-system` link and system profile instead of treating the
//! caller's death as an activation failure.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::deployment::host_lock;
use nod_domain::errors::NodError;
use nod_domain::time::{now, Timestamp};

/// Schema version of the persisted activation record document.
pub const ACTIVATION_RECORD_SCHEMA_VERSION: u32 = 1;

const ACTIVATION_RECORD_FILE: &str = "activation.json";

/// The outcome of a detached activation wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationDone {
    /// Exit status reported by `switch-to-configuration` (or the wrapper).
    pub exit_code: i32,
    /// True when the wrapper could not acquire the deployment lock.
    pub lock_busy: bool,
}

/// Phase exposed by the activation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationPhase {
    /// The detached wrapper is still running (or its result is missing).
    Running,
    /// The wrapper exited zero.
    Succeeded,
    /// The wrapper exited non-zero or its result is missing.
    Failed,
}

/// Static metadata persisted before a detached activation unit is started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivationRecord {
    /// Record schema version.
    pub schema_version: u32,
    /// Unique id for this activation attempt.
    pub activation_id: String,
    /// Host name this activation applies to.
    pub host: String,
    /// Canonical target closure store path.
    pub closure: String,
    /// Activation action (`switch`, `test`, `boot`, ...).
    pub action: String,
    /// Transient systemd unit name (empty for non-detached activation).
    pub unit: String,
    /// Whether the activation runs detached in its own transient unit.
    pub detached: bool,
    /// True when the closure has no NixOS `switch-to-configuration` and runs a
    /// generic activation binary instead.
    #[serde(default)]
    pub generic: bool,
    /// Previous system profile target before activation, when known.
    #[serde(default)]
    pub previous_profile: Option<String>,
    /// Wall-clock start time.
    pub started_at: Timestamp,
    /// File touched by the wrapper once it starts running.
    pub started_path: String,
    /// File written by the wrapper with its final exit status.
    pub done_path: String,
    /// Captured activation stdout.
    pub stdout_path: String,
    /// Captured activation stderr.
    pub stderr_path: String,
}

impl ActivationRecord {
    /// Whether this record describes an activation of `closure` with `action`.
    pub fn matches(&self, closure: &str, action: &str) -> bool {
        self.closure == closure && self.action == action
    }
}

/// Operator/status view of a persisted activation record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivationRecordStatus {
    /// Effective phase derived from the record and its done file.
    pub state: String,
    /// Activation attempt id.
    pub activation_id: String,
    /// Host name.
    pub host: String,
    /// Target closure.
    pub closure: String,
    /// Activation action.
    pub action: String,
    /// Transient unit name.
    pub unit: String,
    /// Start time.
    pub started_at: Timestamp,
    /// Completion time when observed.
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
    /// Exit status when recorded.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Whether failure was deployment-lock contention.
    #[serde(default)]
    pub lock_busy: bool,
    /// Human-readable failure detail.
    #[serde(default)]
    pub detail: Option<String>,
}

/// Durable activation record store rooted next to the deployment lock.
#[derive(Debug, Clone)]
pub struct ActivationRecordStore {
    dir: PathBuf,
}

impl ActivationRecordStore {
    /// Creates the record store in the same directory as `lock_path`.
    pub fn for_lock(lock_path: &Path) -> Self {
        let dir = lock_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("/run/nod"));
        Self {
            dir: dir.to_path_buf(),
        }
    }

    /// Directory holding activation records and logs.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of the latest activation record document.
    pub fn record_path(&self) -> PathBuf {
        self.dir.join(ACTIVATION_RECORD_FILE)
    }

    /// Loads the latest activation record, if any.
    pub fn load(&self) -> Result<Option<ActivationRecord>, NodError> {
        let path = self.record_path();
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(NodError::local_activate(format!(
                    "cannot read activation record {}: {error}",
                    path.display()
                )))
            }
        };
        let record: ActivationRecord = serde_json::from_slice(&raw).map_err(|error| {
            NodError::local_activate(format!(
                "activation record {} is invalid: {error}",
                path.display()
            ))
        })?;
        if record.schema_version != ACTIVATION_RECORD_SCHEMA_VERSION {
            return Err(NodError::local_activate(format!(
                "unsupported activation record schema version {} in {}",
                record.schema_version,
                path.display()
            )));
        }
        Ok(Some(record))
    }

    /// Atomically persists the latest activation record.
    pub fn save(&self, record: &ActivationRecord) -> Result<(), NodError> {
        let raw = serde_json::to_vec_pretty(record)
            .map_err(|error| NodError::internal(format!("cannot serialize activation: {error}")))?;
        write_atomic(&self.record_path(), &raw).map_err(|error| {
            NodError::local_activate(format!(
                "cannot write activation record {}: {error}",
                self.record_path().display()
            ))
        })
    }

    /// Removes the latest activation record (done/log files may remain).
    pub fn clear(&self) -> Result<(), NodError> {
        match fs::remove_file(self.record_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(NodError::local_activate(format!(
                "cannot remove activation record {}: {error}",
                self.record_path().display()
            ))),
        }
    }

    /// Builds unique per-attempt file paths and a record skeleton.
    #[allow(clippy::too_many_arguments)]
    pub fn new_record(
        &self,
        host: &str,
        closure: &str,
        action: &str,
        unit: String,
        detached: bool,
        generic: bool,
        previous_profile: Option<String>,
    ) -> ActivationRecord {
        let activation_id = uuid::Uuid::new_v4().simple().to_string();
        let prefix = format!("activation-{activation_id}");
        let path = |suffix: &str| {
            self.dir
                .join(format!("{prefix}.{suffix}"))
                .display()
                .to_string()
        };
        ActivationRecord {
            schema_version: ACTIVATION_RECORD_SCHEMA_VERSION,
            activation_id,
            host: host.to_string(),
            closure: closure.to_string(),
            action: action.to_string(),
            unit,
            detached,
            generic,
            previous_profile,
            started_at: now(),
            started_path: path("started"),
            done_path: path("done"),
            stdout_path: path("out"),
            stderr_path: path("err"),
        }
    }

    /// Reads a completed exit status, if the wrapper has written a valid one.
    pub fn read_done(&self, record: &ActivationRecord) -> Option<ActivationDone> {
        let raw = fs::read_to_string(&record.done_path).ok()?;
        let mut exit_code = None;
        let mut lock_busy = false;
        for line in raw.lines() {
            if let Some(value) = line.strip_prefix("exit_code=") {
                exit_code = value.trim().parse::<i32>().ok();
            } else if let Some(value) = line.strip_prefix("lock_busy=") {
                lock_busy = matches!(value.trim(), "1" | "true" | "yes");
            }
        }
        exit_code.map(|exit_code| ActivationDone {
            exit_code,
            lock_busy,
        })
    }

    /// Whether the wrapper has started running (touched its started marker).
    pub fn started(&self, record: &ActivationRecord) -> bool {
        Path::new(&record.started_path).exists()
    }

    /// Reads the captured stdout/stderr marker stream.
    pub fn captured_output(&self, record: &ActivationRecord) -> String {
        let mut text = String::new();
        if let Ok(out) = fs::read_to_string(&record.stdout_path) {
            text.push_str(&out);
        }
        if let Ok(err) = fs::read_to_string(&record.stderr_path) {
            text.push_str(&err);
        }
        text
    }

    /// Effective phase and completion metadata for `record`.
    pub fn status_of(&self, record: &ActivationRecord) -> ActivationRecordStatus {
        let done = self.read_done(record);
        let finished_at = done.and_then(|_| {
            fs::metadata(&record.done_path)
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .map(Timestamp::from)
        });
        let (state, exit_code, lock_busy, detail) = match done {
            Some(done) if done.lock_busy => (
                "failed".to_string(),
                Some(done.exit_code),
                true,
                Some("deployment lock was held by another process".to_string()),
            ),
            Some(done) if done.exit_code == 0 => ("succeeded".to_string(), Some(0), false, None),
            Some(done) => (
                "failed".to_string(),
                Some(done.exit_code),
                false,
                Some(format!("activation exited with status {}", done.exit_code)),
            ),
            None => ("running".to_string(), None, false, None),
        };
        ActivationRecordStatus {
            state,
            activation_id: record.activation_id.clone(),
            host: record.host.clone(),
            closure: record.closure.clone(),
            action: record.action.clone(),
            unit: record.unit.clone(),
            started_at: record.started_at,
            finished_at,
            exit_code,
            lock_busy,
            detail,
        }
    }
}

/// Parameters for the detached shell wrapper that owns one activation.
pub struct DetachedWrapper<'a> {
    /// Deployment lock held by the wrapper for the whole switch.
    pub lock_path: &'a Path,
    /// Marker written when the wrapper begins running.
    pub started_path: &'a Path,
    /// File receiving the wrapper's final exit status.
    pub done_path: &'a Path,
    /// Captured stdout file.
    pub stdout_path: &'a Path,
    /// Captured stderr file.
    pub stderr_path: &'a Path,
    /// Absolute path to `flock`.
    pub flock_program: &'a Path,
    /// Seconds the wrapper waits for the launcher's lock handoff.
    pub lock_wait_secs: u32,
    /// Shell command performing the actual switch or activation.
    pub activation_command: &'a str,
}

/// Builds the POSIX shell script executed by the detached transient unit.
///
/// The wrapper touches `<done>` only after releasing the deployment lock so a
/// reader that observes completion can safely acquire the lock itself. The
/// lock acquisition waits briefly for the launching process to finish its
/// spawn handoff and then drops it.
pub fn detached_wrapper_script(wrapper: &DetachedWrapper<'_>) -> String {
    let quote = |path: &Path| host_lock::shell_quote(&path.display().to_string());
    let lock = quote(wrapper.lock_path);
    let started = quote(wrapper.started_path);
    let done = quote(wrapper.done_path);
    let stdout = quote(wrapper.stdout_path);
    let stderr = quote(wrapper.stderr_path);
    let flock = quote(wrapper.flock_program);
    let wait_secs = wrapper.lock_wait_secs;
    let activation = wrapper.activation_command;
    format!(
        "#!/bin/sh\n\
         set -u\n\
         : > {started} || exit 1\n\
         exec 9>>{lock} || {{ printf 'exit_code=1\\n' > {done}; exit 1; }}\n\
         if ! {flock} -w {wait_secs} 9; then\n\
           printf 'exit_code=75\\nlock_busy=1\\n' > {done}\n\
           exit 75\n\
         fi\n\
         (\n\
         {activation}\n\
         ) >>{stdout} 2>>{stderr}\n\
         code=$?\n\
         exec 9>&-\n\
         printf 'exit_code=%s\\n' \"$code\" > {done}\n\
         exit \"$code\"\n"
    )
}

/// Builds the shell command that updates the profile when needed and invokes
/// the closure's activation binary.
pub fn activation_command(
    nix_env: Option<&Path>,
    profile_path: &Path,
    switch_bin: &Path,
    action: &str,
    closure: &Path,
    generic: bool,
) -> String {
    let quote = |path: &Path| host_lock::shell_quote(&path.display().to_string());
    let switch = format!("{} {}", quote(switch_bin), host_lock::shell_word(action));
    if generic || !matches!(action, "switch" | "boot") {
        return switch;
    }
    match nix_env {
        Some(nix_env) => format!(
            "{} -p {} --set {} && {}",
            quote(nix_env),
            quote(profile_path),
            quote(closure),
            switch
        ),
        None => format!(
            "nix-env -p {} --set {} && {}",
            quote(profile_path),
            quote(closure),
            switch
        ),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("activation");
    let temp_path = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        use std::io::Write;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_wrapper(script: &str, filename: &str) -> std::process::ExitStatus {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(filename);
        fs::write(&path, script).unwrap();
        Command::new("sh").arg(&path).status().unwrap()
    }

    #[test]
    fn record_round_trips_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let store = ActivationRecordStore::for_lock(&dir.path().join("deploy.lock"));
        let record = store.new_record(
            "host",
            "/nix/store/target",
            "switch",
            "nod-activate-host-1".to_string(),
            true,
            false,
            Some("/nix/store/old".to_string()),
        );
        store.save(&record).unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded, record);
        assert_eq!(loaded.previous_profile.as_deref(), Some("/nix/store/old"));
        store.clear().unwrap();
        assert!(store.load().unwrap().is_none());
    }

    #[test]
    fn wrapper_records_success_and_runs_the_activation_under_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("deploy.lock");
        let started = dir.path().join("started");
        let done = dir.path().join("done");
        let out = dir.path().join("out");
        let err = dir.path().join("err");
        let log = dir.path().join("activation.log");
        let flock = dir.path().join("flock");
        // A tiny executable stand-in for util-linux flock in this unit test.
        fs::write(&flock, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(&flock).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        fs::set_permissions(&flock, perms).unwrap();
        let command = format!("printf 'restarting the following units: web.service\\n'\nprintf '%s\\n' ok >> '{}'\nexit 0", log.display());
        let script = detached_wrapper_script(&DetachedWrapper {
            lock_path: &lock,
            started_path: &started,
            done_path: &done,
            stdout_path: &out,
            stderr_path: &err,
            flock_program: &flock,
            lock_wait_secs: 5,
            activation_command: &command,
        });
        let status = run_wrapper(&script, "wrapper.sh");
        assert!(status.success());
        assert!(started.exists());
        assert!(lock.exists());
        let done = fs::read_to_string(&done).unwrap();
        assert_eq!(done.trim(), "exit_code=0");
        assert!(fs::read_to_string(&out).unwrap().contains("web.service"));
        assert_eq!(fs::read_to_string(&log).unwrap().trim(), "ok");
    }

    #[test]
    fn wrapper_records_nonzero_failure_and_lock_busy() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("deploy.lock");
        let started = dir.path().join("started");
        let done = dir.path().join("done");
        let out = dir.path().join("out");
        let err = dir.path().join("err");
        let flock = dir.path().join("flock");
        fs::write(&flock, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&flock, fs::Permissions::from_mode(0o755)).unwrap();
        let script = detached_wrapper_script(&DetachedWrapper {
            lock_path: &lock,
            started_path: &started,
            done_path: &done,
            stdout_path: &out,
            stderr_path: &err,
            flock_program: &flock,
            lock_wait_secs: 5,
            activation_command: "echo broken >&2; exit 42",
        });
        let status = run_wrapper(&script, "wrapper.sh");
        assert_eq!(status.code(), Some(42));
        assert_eq!(fs::read_to_string(&done).unwrap().trim(), "exit_code=42");

        let busy_done = dir.path().join("busy.done");
        let busy_flock = dir.path().join("busy-flock");
        fs::write(&busy_flock, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&busy_flock, fs::Permissions::from_mode(0o755)).unwrap();
        let script = detached_wrapper_script(&DetachedWrapper {
            lock_path: &lock,
            started_path: &dir.path().join("busy.started"),
            done_path: &busy_done,
            stdout_path: &out,
            stderr_path: &err,
            flock_program: &busy_flock,
            lock_wait_secs: 5,
            activation_command: "echo should-not-run >&2; exit 0",
        });
        let status = run_wrapper(&script, "busy.sh");
        assert_eq!(status.code(), Some(75));
        assert_eq!(
            fs::read_to_string(&busy_done).unwrap(),
            "exit_code=75\nlock_busy=1\n"
        );
    }

    #[test]
    fn activation_command_pins_profile_only_for_switch_and_boot() {
        let command = activation_command(
            Some(Path::new("/bin/nix-env")),
            Path::new("/nix/var/nix/profiles/system"),
            Path::new("/nix/store/sys/bin/switch-to-configuration"),
            "switch",
            Path::new("/nix/store/sys"),
            false,
        );
        assert!(command
            .contains("'/bin/nix-env' -p '/nix/var/nix/profiles/system' --set '/nix/store/sys'"));
        assert!(command.contains("'/nix/store/sys/bin/switch-to-configuration' switch"));
        let test_command = activation_command(
            Some(Path::new("/bin/nix-env")),
            Path::new("/nix/var/nix/profiles/system"),
            Path::new("/nix/store/sys/bin/switch-to-configuration"),
            "test",
            Path::new("/nix/store/sys"),
            false,
        );
        assert_eq!(
            test_command,
            "'/nix/store/sys/bin/switch-to-configuration' test"
        );
        let generic = activation_command(
            Some(Path::new("/bin/nix-env")),
            Path::new("/nix/var/nix/profiles/system"),
            Path::new("/nix/store/app/bin/activate"),
            "switch",
            Path::new("/nix/store/app"),
            true,
        );
        assert_eq!(generic, "'/nix/store/app/bin/activate' switch");
    }
}
