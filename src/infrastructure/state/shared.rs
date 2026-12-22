//! Shared state-directory filesystem helpers.
//!
//! State layout (H3):
//! - `<state-dir>` mode `0750` (not group-writable, so group members cannot
//!   rename the private directory);
//! - `<state-dir>/private` mode `0700` for daemon-only state;
//! - `<state-dir>/shared` mode `2770` (setgid) for sync/provider state and
//!   locks, with files mode `0660` regardless of the caller's umask.
//!
//! Mutating writes go through a unique temporary file in the same directory
//! and an atomic rename. Private state is never group-writable.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use uuid::Uuid;

/// State root directory mode: owner rwx, group r-x, no access for others.
pub(crate) const STATE_ROOT_MODE: u32 = 0o750;
/// Shared state directory mode: setgid, owner and group rwx, no others.
pub(crate) const SHARED_DIR_MODE: u32 = 0o2770;
/// Shared state file mode: owner and group rw, no access for others.
pub(crate) const SHARED_FILE_MODE: u32 = 0o660;
/// Daemon-private directory mode: owner-only.
pub(crate) const PRIVATE_DIR_MODE: u32 = 0o700;
/// Daemon-private file mode: owner read/write only.
pub(crate) const PRIVATE_FILE_MODE: u32 = 0o600;

/// The shared subdirectory of a state directory (`<state-dir>/shared`).
pub fn shared_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("shared")
}

/// The daemon-private subdirectory of a state directory
/// (`<state-dir>/private`).
pub fn private_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("private")
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Ensures `path` has the requested permission bits.
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    let metadata = fs::metadata(path)?;
    if metadata.permissions().mode() & 0o7777 != mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Gives `path` the group of its parent directory, ignoring failures.
///
/// A process may only chown a file to a group it belongs to. When the state
/// directory is group-owned by the service group, members can hand files to
/// that group; outside that case the file keeps the process's group.
fn chgrp_to_parent(path: &Path) -> io::Result<()> {
    let parent = parent_of(path);
    let gid = fs::metadata(parent)?.gid();
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path for the call duration.
    let result = unsafe { libc::chown(c_path.as_ptr(), u32::MAX, gid) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn share_file(file: &File, path: &Path) -> io::Result<()> {
    file.set_permissions(fs::Permissions::from_mode(SHARED_FILE_MODE))?;
    let _ = chgrp_to_parent(path);
    Ok(())
}

/// Creates the state layout (`0750` root, `0700` private, `2770` shared).
pub fn ensure_state_layout(state_dir: &Path) -> io::Result<()> {
    if state_dir.as_os_str().is_empty() || state_dir == Path::new(".") {
        return Ok(());
    }
    let existed = state_dir.exists();
    if !existed {
        fs::create_dir_all(state_dir)?;
    }
    let metadata = fs::metadata(state_dir)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", state_dir.display()),
        ));
    }
    set_mode(state_dir, STATE_ROOT_MODE)?;
    ensure_private_dir(&private_dir(state_dir))?;
    ensure_shared_dir(&shared_dir(state_dir))?;
    Ok(())
}

/// Moves a legacy shared file or directory into the shared subdirectory.
fn move_legacy_path(src: &Path, dst: &Path) -> io::Result<()> {
    if !src.exists() || dst.exists() {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(src, dst)
}

/// Migrates current-phase shared files from the state root into `shared/`.
///
/// Existing files in `<state-dir>` (phase D layout) are moved when the new
/// path is absent; existing new files always win and legacy files are left
/// untouched. Legacy approvals are migrated separately by the daemon.
pub fn migrate_legacy_shared_state(state_dir: &Path) -> io::Result<()> {
    ensure_state_layout(state_dir)?;
    let shared = shared_dir(state_dir);
    for name in ["state.json", "sync.lock", "events.jsonl"] {
        move_legacy_path(&state_dir.join(name), &shared.join(name))?;
    }
    if let Ok(entries) = fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_text = name.to_string_lossy();
            if name_text.starts_with("events.jsonl.") {
                move_legacy_path(&entry.path(), &shared.join(&name))?;
            }
        }
    }
    let legacy_providers = state_dir.join("providers");
    let shared_providers = shared.join("providers");
    if legacy_providers.is_dir() {
        if !shared_providers.exists() {
            move_legacy_path(&legacy_providers, &shared_providers)?;
            ensure_shared_dir(&shared_providers)?;
        } else {
            for entry in fs::read_dir(&legacy_providers)?.flatten() {
                move_legacy_path(&entry.path(), &shared_providers.join(entry.file_name()))?;
            }
        }
    }
    Ok(())
}

/// Sets the shared directory mode (`2770`), falling back to `0770` where the
/// filesystem/sandbox forbids setting the setgid bit.
fn set_shared_dir_mode(dir: &Path) -> io::Result<()> {
    match set_mode(dir, SHARED_DIR_MODE) {
        Ok(()) => Ok(()),
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(libc::EPERM) =>
        {
            set_mode(dir, SHARED_DIR_MODE & 0o777)
        }
        Err(error) => Err(error),
    }
}

/// Creates `dir` when missing and ensures it has mode `2770` (setgid).
pub(crate) fn ensure_shared_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir == Path::new(".") {
        return Ok(());
    }
    let existed = dir.exists();
    if !existed {
        fs::create_dir_all(dir)?;
    }
    let metadata = fs::metadata(dir)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", dir.display()),
        ));
    }
    set_shared_dir_mode(dir)?;
    if !existed {
        let _ = chgrp_to_parent(dir);
    }
    Ok(())
}

/// Writes `bytes` atomically to `path` with shared-file permissions.
pub(crate) fn write_atomic_shared(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = parent_of(path);
    ensure_shared_dir(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        share_file(&file, &temp_path)?;
        drop(file);
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Creates a daemon-private directory with mode `0700`.
pub(crate) fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir == Path::new(".") {
        return Ok(());
    }
    let existed = dir.exists();
    if !existed {
        fs::create_dir_all(dir)?;
    }
    let metadata = fs::metadata(dir)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", dir.display()),
        ));
    }
    if metadata.permissions().mode() & 0o7777 != PRIVATE_DIR_MODE {
        fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))?;
    }
    if !existed {
        let _ = chgrp_to_parent(dir);
    }
    Ok(())
}

/// Writes `bytes` atomically to a daemon-private path with mode `0600`.
pub(crate) fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = parent_of(path);
    ensure_private_dir(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("private");
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        drop(file);
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Opens (creating when needed) a daemon-private `flock` target with mode
/// `0600`.
pub(crate) fn open_private_lock(path: &Path) -> io::Result<File> {
    ensure_private_dir(parent_of(path))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    let _ = file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE));
    let _ = chgrp_to_parent(path);
    Ok(file)
}

/// Writes `bytes` atomically to a public state-root path (for example
/// `audit.pub`) with mode `0644` without changing the parent directory mode.
pub(crate) fn write_atomic_public(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = parent_of(path);
    if !parent.as_os_str().is_empty() && parent != Path::new(".") {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("public");
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        let _ = chgrp_to_parent(&temp_path);
        drop(file);
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Opens (creating when needed) a shared `flock` target with mode `0660`.
pub(crate) fn open_shared_lock(path: &Path) -> io::Result<File> {
    ensure_shared_dir(parent_of(path))?;
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            // An older lock file may be group-readable only; `flock` still
            // works on a read-only descriptor while the state dir itself is
            // group-writable for the atomic replace.
            OpenOptions::new().read(true).open(path)?
        }
        Err(error) => return Err(error),
    };
    let _ = file.set_permissions(fs::Permissions::from_mode(SHARED_FILE_MODE));
    let _ = chgrp_to_parent(path);
    Ok(file)
}

/// Creates a new PID lock file exclusively with shared-file permissions.
pub(crate) fn create_shared_file_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    ensure_shared_dir(parent_of(path))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.flush()?;
        share_file(&file, path)
    })();
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

/// Opens an append-only shared file, creating it with mode `0660`.
pub(crate) fn open_shared_append(path: &Path) -> io::Result<File> {
    ensure_shared_dir(parent_of(path))?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let _ = file.set_permissions(fs::Permissions::from_mode(SHARED_FILE_MODE));
    let _ = chgrp_to_parent(path);
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn atomic_write_creates_a_shared_group_file_and_state_dir() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let path = state_dir.join("state.json");
        write_atomic_shared(&path, b"{}").unwrap();

        let dir_mode = fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, SHARED_DIR_MODE & 0o777);
        let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, SHARED_FILE_MODE);
        assert_eq!(
            fs::metadata(&path).unwrap().gid(),
            fs::metadata(&state_dir).unwrap().gid()
        );
        let entries: Vec<_> = fs::read_dir(&state_dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "temporary files must be renamed away");
    }

    #[test]
    fn locks_and_exclusive_files_are_group_writable() {
        let dir = tempdir().unwrap();
        let lock = dir.path().join("state.lock");
        let _guard = open_shared_lock(&lock).unwrap();
        let mode = fs::metadata(&lock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, SHARED_FILE_MODE);

        let pid = dir.path().join("sync.lock");
        create_shared_file_new(&pid, b"123\n").unwrap();
        let mode = fs::metadata(&pid).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, SHARED_FILE_MODE);
        assert_eq!(
            fs::metadata(&pid).unwrap().gid(),
            fs::metadata(dir.path()).unwrap().gid()
        );
        assert!(create_shared_file_new(&pid, b"456\n").is_err());
    }

    #[test]
    fn state_layout_sets_root_private_and_shared_modes() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("nod");
        ensure_state_layout(&state_dir).unwrap();
        assert_eq!(
            fs::metadata(&state_dir).unwrap().permissions().mode() & 0o7777,
            STATE_ROOT_MODE
        );
        assert_eq!(
            fs::metadata(private_dir(&state_dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            PRIVATE_DIR_MODE
        );
        assert_eq!(
            fs::metadata(shared_dir(&state_dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            SHARED_DIR_MODE & 0o777
        );
    }

    #[test]
    fn legacy_shared_files_migrate_into_shared_subdirectory() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("nod");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(state_dir.join("state.json"), "{\"version\":2}").unwrap();
        fs::write(state_dir.join("events.jsonl"), "line\n").unwrap();
        fs::write(state_dir.join("events.jsonl.1"), "old\n").unwrap();
        fs::create_dir_all(state_dir.join("providers")).unwrap();
        fs::write(state_dir.join("providers/example.ownership.json"), "{}").unwrap();

        migrate_legacy_shared_state(&state_dir).unwrap();

        let shared = shared_dir(&state_dir);
        assert_eq!(
            fs::read_to_string(shared.join("state.json")).unwrap(),
            "{\"version\":2}"
        );
        assert_eq!(
            fs::read_to_string(shared.join("events.jsonl")).unwrap(),
            "line\n"
        );
        assert_eq!(
            fs::read_to_string(shared.join("events.jsonl.1")).unwrap(),
            "old\n"
        );
        assert_eq!(
            fs::read_to_string(shared.join("providers/example.ownership.json")).unwrap(),
            "{}"
        );
        assert!(!state_dir.join("state.json").exists());
        assert!(!state_dir.join("providers").exists());
        assert_eq!(
            fs::metadata(shared.join("providers"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            SHARED_DIR_MODE & 0o777
        );
        // Idempotent on the new layout.
        migrate_legacy_shared_state(&state_dir).unwrap();
    }
}
