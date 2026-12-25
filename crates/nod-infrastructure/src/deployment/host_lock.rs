//! Target-side deployment lock (`/run/nod/deploy.lock`, ADR-050).
//!
//! The lock serializes activation, rollback and health verification on one
//! host. Local callers use an in-process non-blocking `flock`; remote callers
//! wrap the command in `flock -n -E 75` and map exit code 75 to
//! [`NodError::Busy`].

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use nod_domain::errors::NodError;

/// Default lock path on every target host.
pub const DEFAULT_DEPLOY_LOCK_PATH: &str = "/run/nod/deploy.lock";
/// Exit code reserved by `flock -E 75` for lock contention.
pub const LOCK_BUSY_EXIT_CODE: i32 = 75;
/// Verdict reason returned when health verification cannot take the lock.
pub const DEPLOYMENT_IN_PROGRESS_REASON: &str = "deployment in progress";

/// Default lock path as an owned path.
pub fn default_lock_path() -> PathBuf {
    PathBuf::from(DEFAULT_DEPLOY_LOCK_PATH)
}

/// Why a local lock acquisition did not return a guard.
#[derive(Debug)]
pub enum LocalLockError {
    /// Another process holds the lock.
    Busy,
    /// The lock file or its directory could not be opened/created.
    Io(io::Error),
}

/// A held local deployment lock; dropping the guard closes the descriptor and
/// releases the `flock`.
#[derive(Debug)]
pub struct LocalHostLock {
    _file: File,
}

/// Tries to acquire the local deployment lock without blocking.
pub fn try_acquire_local(lock_path: &Path) -> Result<LocalHostLock, LocalLockError> {
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(LocalLockError::Io)?;
        }
    }
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            // A non-root health check may only be able to open the lock file
            // created by a privileged deployment. Linux `flock` works on a
            // read-only descriptor too.
            OpenOptions::new()
                .read(true)
                .open(lock_path)
                .map_err(LocalLockError::Io)?
        }
        Err(error) => return Err(LocalLockError::Io(error)),
    };

    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: flock only needs a valid descriptor; the File stays alive in
        // the returned guard for the duration of the lock.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock
                || error.raw_os_error() == Some(libc::EWOULDBLOCK)
            {
                return Err(LocalLockError::Busy);
            }
            return Err(LocalLockError::Io(error));
        }
    }
    Ok(LocalHostLock { _file: file })
}

/// Acquires the local lock or returns the typed `host.busy` error.
pub fn acquire_local_or_busy(lock_path: &Path, host: &str) -> Result<LocalHostLock, NodError> {
    match try_acquire_local(lock_path) {
        Ok(guard) => Ok(guard),
        Err(LocalLockError::Busy) => Err(host_busy_error(host)),
        Err(LocalLockError::Io(error)) => Err(NodError::config(format!(
            "cannot acquire deployment lock {}: {error}",
            lock_path.display()
        ))),
    }
}

/// Acquires the local deployment lock for a non-blocking health observation.
///
/// Returns `Ok(None)` when the lock file does not exist and an unprivileged
/// probe cannot create it: no deployment can hold a lock on a file that does
/// not exist. Any other I/O failure is returned so the caller can report the
/// host as unverified rather than healthy.
pub fn try_acquire_for_health(lock_path: &Path) -> Result<Option<LocalHostLock>, LocalLockError> {
    match try_acquire_local(lock_path) {
        Ok(guard) => Ok(Some(guard)),
        Err(LocalLockError::Busy) => Err(LocalLockError::Busy),
        Err(LocalLockError::Io(error)) => {
            let lock_absent = matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) && matches!(
                fs::symlink_metadata(lock_path),
                Err(meta) if meta.kind() == io::ErrorKind::NotFound
            );
            if lock_absent {
                Ok(None)
            } else {
                Err(LocalLockError::Io(error))
            }
        }
    }
}

/// The typed busy error for a host whose deployment lock is held.
pub fn host_busy_error(host: &str) -> NodError {
    NodError::busy(format!("host {host} is being deployed by another process"))
}

/// Whether an exit status is the `flock -E 75` deployment-lock contention code.
pub fn is_lock_busy_status(status: &ExitStatus) -> bool {
    status.code() == Some(LOCK_BUSY_EXIT_CODE)
}

/// Single-quotes a string for a POSIX shell.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Leaves harmless shell words (paths with no spaces/metacharacters) bare and
/// quotes everything else. Keeps the documented `/run/nod` form readable.
pub fn shell_word(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_./:@%+=,".contains(character))
    {
        value.to_string()
    } else {
        shell_quote(value)
    }
}

fn lock_parent(lock_path: &Path) -> String {
    lock_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/run/nod"))
        .display()
        .to_string()
}

/// Builds the remote command wrapper:
/// `mkdir -p <dir> && flock -n -E 75 <lock> sh -c '<quoted command>'`.
pub fn wrap_remote_command_with_lock(lock_path: &Path, command: &str) -> String {
    let parent = shell_word(&lock_parent(lock_path));
    let lock = shell_word(&lock_path.display().to_string());
    format!(
        "mkdir -p {parent} && flock -n -E 75 {lock} sh -c {}",
        shell_quote(command)
    )
}

/// Wraps a remote probe command so the remote shell runs the lock check before
/// `command` (normally `sh -s`, whose stdin carries the probe script).
pub fn wrap_remote_probe_with_lock(lock_path: &Path, command: &str) -> String {
    let parent = shell_word(&lock_parent(lock_path));
    let lock = shell_word(&lock_path.display().to_string());
    let inner = format!("mkdir -p {parent} && exec flock -n -E 75 {lock} {command}");
    format!("sh -c {}", shell_quote(&inner))
}

/// Builds the local shell script used when a non-root process cannot create
/// `/run/nod` and runs the activation/rollback under `sudo -n sh -c`.
pub fn wrap_local_command_with_lock(lock_path: &Path, program: &str, args: &[&str]) -> String {
    let parent = shell_word(&lock_parent(lock_path));
    let lock = shell_word(&lock_path.display().to_string());
    let inner = std::iter::once(program)
        .chain(args.iter().copied())
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ");
    format!("mkdir -p {parent} && exec flock -n -E 75 {lock} {inner}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_application::contract::{ApiError, ErrorKind};
    use std::os::unix::process::ExitStatusExt;

    /// Acquires the lock after a guard was dropped, tolerating a *transient*
    /// `Busy` while another thread of the test process is between `fork` and
    /// `exec` (the forked child inherits the open file description and keeps
    /// the `flock` alive until its CLOEXEC descriptor closes at `exec`).
    ///
    /// The deadline is still bounded, so a lock that is genuinely never
    /// released fails the test.
    fn acquire_after_drop(lock_path: &Path) -> Result<LocalHostLock, LocalLockError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match try_acquire_local(lock_path) {
                Err(LocalLockError::Busy) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                other => return other,
            }
        }
    }

    #[test]
    fn local_lock_is_exclusive_and_release_unblocks() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("nested/deploy.lock");
        let first = try_acquire_local(&lock_path).expect("first lock acquired");
        match try_acquire_local(&lock_path) {
            Err(LocalLockError::Busy) => {}
            other => panic!("expected busy, got {other:?}"),
        }
        drop(first);
        let _second = acquire_after_drop(&lock_path).expect("lock released on drop");
    }

    #[test]
    fn duplicated_open_file_description_keeps_flock_held_after_guard_drop() {
        // `flock` locks belong to the open file description, not the File
        // wrapper: a duplicated/inherited descriptor keeps the lock after the
        // original guard is dropped until the last descriptor closes. This is
        // the mechanism behind the bounded retry above.
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("deploy.lock");
        let first = try_acquire_local(&lock_path).expect("first lock acquired");
        let duplicate = first._file.try_clone().expect("descriptor clone");
        drop(first);
        assert!(matches!(
            try_acquire_local(&lock_path),
            Err(LocalLockError::Busy)
        ));
        drop(duplicate);
        let _second =
            acquire_after_drop(&lock_path).expect("lock released once last descriptor closes");
    }

    #[test]
    fn busy_error_maps_to_host_busy_contract() {
        let error = host_busy_error("web-01");
        assert!(matches!(error, NodError::Busy { .. }));
        assert!(error.to_string().contains("host web-01"));
        let api: ApiError = error.into();
        assert_eq!(api.body.kind, ErrorKind::Busy);
        assert_eq!(api.body.code, "host.busy");
        assert!(api.body.retryable);
        assert_eq!(api.exit_code(), 4);
    }

    #[test]
    fn flock_exit_75_is_recognized() {
        let busy = ExitStatus::from_raw(75 << 8);
        let success = ExitStatus::from_raw(0);
        assert!(is_lock_busy_status(&busy));
        assert!(!is_lock_busy_status(&success));
    }

    #[test]
    fn remote_command_wrapper_contains_flock_and_quotes_the_command() {
        let wrapped = wrap_remote_command_with_lock(
            Path::new(DEFAULT_DEPLOY_LOCK_PATH),
            "sudo nix-env --set /nix/store/abc && '/nix/store/abc/bin/switch' switch",
        );
        assert!(
            wrapped.starts_with("mkdir -p /run/nod && flock -n -E 75 /run/nod/deploy.lock sh -c '")
        );
        assert!(wrapped.contains("switch"));
        assert!(wrapped.ends_with('\''));
    }

    #[test]
    fn wrappers_handle_paths_with_spaces() {
        let lock = Path::new("/tmp/nod lock/deploy.lock");
        let wrapped = wrap_remote_command_with_lock(lock, "echo it's ok");
        assert!(wrapped.contains("mkdir -p '/tmp/nod lock'"));
        assert!(wrapped.contains("'/tmp/nod lock/deploy.lock'"));
        assert!(wrapped.contains("sh -c 'echo it'\\''s ok'"));
        let probe = wrap_remote_probe_with_lock(lock, "sh -s");
        assert!(probe.starts_with("sh -c '"));
        assert!(probe.contains("flock -n -E 75"));
        assert!(probe.contains("deploy.lock"));
        assert!(probe.contains("sh -s"));
        let local = wrap_local_command_with_lock(lock, "sh", &["-c", "echo hi"]);
        assert!(local.contains("exec flock -n -E 75 '/tmp/nod lock/deploy.lock'"));
        assert!(local.contains("'sh' '-c' 'echo hi'"));
    }

    #[test]
    fn remote_wrapper_fails_with_the_reserved_exit_code_when_held() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("deploy.lock");
        let _held = try_acquire_local(&lock_path).expect("lock acquired");
        let wrapped = wrap_remote_command_with_lock(&lock_path, "echo ran");
        let output = std::process::Command::new("sh")
            .args(["-c", &wrapped])
            .output()
            .expect("shell runs");
        assert_eq!(output.status.code(), Some(LOCK_BUSY_EXIT_CODE));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("ran"));
    }

    #[test]
    fn remote_wrapper_runs_the_command_when_the_lock_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("nested/deploy.lock");
        let wrapped = wrap_remote_command_with_lock(&lock_path, "echo ran");
        let output = std::process::Command::new("sh")
            .args(["-c", &wrapped])
            .output()
            .expect("shell runs");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ran");
        assert!(lock_path.exists());
    }

    #[test]
    fn remote_probe_wrapper_runs_the_stdin_script_when_free_and_exits_75_when_held() {
        use std::io::Write;
        use std::process::Stdio;

        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("deploy.lock");
        let wrapped = wrap_remote_probe_with_lock(&lock_path, "sh -s");

        let mut child = std::process::Command::new("sh")
            .args(["-c", &wrapped])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("shell runs");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"echo probe-ok")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "probe-ok");

        let _held = try_acquire_local(&lock_path).expect("lock held");
        let mut child = std::process::Command::new("sh")
            .args(["-c", &wrapped])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("shell runs");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"echo probe-busy")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(LOCK_BUSY_EXIT_CODE));
        assert!(String::from_utf8_lossy(&output.stdout).is_empty());
    }

    #[test]
    fn health_lock_treats_a_missing_unwritable_lock_file_as_unlocked() {
        // A non-root process cannot create /run/nod, but if the lock file is
        // absent no deployment can hold it.
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let lock_path = dir.path().join("deploy.lock");
        let outcome = try_acquire_for_health(&lock_path).expect("absent lock is not busy");
        assert!(outcome.is_none());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
