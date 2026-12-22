//! Shared state-directory filesystem helpers.
//!
//! The daemon and operators run as different accounts in one service group.
//! The state directory is `0770`, shared files are `0660`, and files take the
//! directory's group so every member of the service group can read and write
//! approvals, audit, sync and provider state. Mutating writes go through a
//! unique temporary file in the same directory and an atomic rename.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use uuid::Uuid;

/// State directory mode: owner and group rwx, no access for others.
pub(crate) const STATE_DIR_MODE: u32 = 0o770;
/// Shared state file mode: owner and group rw, no access for others.
pub(crate) const SHARED_FILE_MODE: u32 = 0o660;
/// Daemon-private directory mode: owner-only.
pub(crate) const PRIVATE_DIR_MODE: u32 = 0o700;
/// Daemon-private file mode: owner read/write only.
pub(crate) const PRIVATE_FILE_MODE: u32 = 0o600;

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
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

/// Creates `dir` when missing and ensures it has mode `0770`.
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
    if metadata.permissions().mode() & 0o777 != STATE_DIR_MODE {
        fs::set_permissions(dir, fs::Permissions::from_mode(STATE_DIR_MODE))?;
    }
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
    if metadata.permissions().mode() & 0o777 != PRIVATE_DIR_MODE {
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
        assert_eq!(dir_mode, STATE_DIR_MODE);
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
}
