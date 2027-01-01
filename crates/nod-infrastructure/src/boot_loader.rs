//! Local boot loader environment adapter (ADR-099).
//!
//! Reads `/run/booted-system`, `/nix/var/nix/profiles/system`,
//! `/boot/loader/entries` (matched to `init=`), the `LoaderBootCountPath` EFI
//! variable and the mounted filesystem labels.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::deployment::host_lock::{self, LocalHostLock};
use nod_domain::boot_assessment::{
    BootAssessmentContract, BootLoaderSnapshot, BootSpec, DeviceLayoutContract, LoaderEntry,
    MountedLayout,
};
use nod_domain::errors::NodError;
use nod_domain::ports::boot_loader::{BootDeploymentLock, BootLoaderPort};

/// Default load path of the systemd-boot boot counter EFI variable.
pub const LOADER_BOOT_COUNT_PATH_VAR: &str =
    "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

/// Local boot loader adapter with injectable paths for tests.
#[derive(Debug, Clone)]
pub struct LocalBootLoader {
    booted_system: PathBuf,
    profile_path: PathBuf,
    entries_dir: PathBuf,
    efi_var: PathBuf,
    mountinfo_path: PathBuf,
    by_label_dir: PathBuf,
    lock_path: PathBuf,
}

struct LocalBootDeploymentLock {
    _guard: LocalHostLock,
}

impl BootDeploymentLock for LocalBootDeploymentLock {}

impl LocalBootLoader {
    /// Real host paths.
    pub fn new() -> Self {
        Self {
            booted_system: PathBuf::from("/run/booted-system"),
            profile_path: PathBuf::from("/nix/var/nix/profiles/system"),
            entries_dir: PathBuf::from("/boot/loader/entries"),
            efi_var: PathBuf::from(LOADER_BOOT_COUNT_PATH_VAR),
            mountinfo_path: PathBuf::from("/proc/self/mountinfo"),
            by_label_dir: PathBuf::from("/dev/disk/by-label"),
            lock_path: host_lock::default_lock_path(),
        }
    }

    /// Explicit paths (unit tests).
    #[allow(clippy::too_many_arguments)]
    pub fn with_paths(
        booted_system: PathBuf,
        profile_path: PathBuf,
        entries_dir: PathBuf,
        efi_var: PathBuf,
        mountinfo_path: PathBuf,
        by_label_dir: PathBuf,
        lock_path: PathBuf,
    ) -> Self {
        Self {
            booted_system,
            profile_path,
            entries_dir,
            efi_var,
            mountinfo_path,
            by_label_dir,
            lock_path,
        }
    }
}

impl Default for LocalBootLoader {
    fn default() -> Self {
        Self::new()
    }
}

fn closure_target(path: &Path) -> Option<String> {
    fs::canonicalize(path)
        .ok()
        .map(|resolved| resolved.display().to_string())
}

fn read_bootspec(closure_root: &Path) -> Option<BootSpec> {
    let raw = fs::read_to_string(closure_root.join("boot.json")).ok()?;
    BootSpec::from_json_str(&raw).ok()
}

fn read_entries(dir: &Path) -> Result<Vec<LoaderEntry>, NodError> {
    let read_dir = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(NodError::config(format!(
                "cannot read loader entries {}: {error}",
                dir.display()
            )))
        }
    };
    let mut entries = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|error| {
            NodError::config(format!(
                "cannot read loader entries {}: {error}",
                dir.display()
            ))
        })?;
        let file_name = entry.file_name().to_string_lossy().to_string();
        if !file_name.ends_with(".conf") {
            continue;
        }
        let raw = match fs::read_to_string(entry.path()) {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        let mut init = None;
        for line in raw.lines() {
            let Some(rest) = line.strip_prefix("options ") else {
                continue;
            };
            for token in rest.split_whitespace() {
                if let Some(value) = token.strip_prefix("init=") {
                    init = Some(value.to_string());
                    break;
                }
            }
            if init.is_some() {
                break;
            }
        }
        // Entries without an `init=` option cannot match a NixOS system
        // closure (for example a firmware shell entry); ignore them.
        let Some(init) = init else {
            continue;
        };
        entries.push(LoaderEntry {
            name: file_name,
            init: Some(init),
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

fn read_efi_var(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < 4 {
        return None;
    }
    let units: Vec<u16> = bytes[4..]
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    let text = String::from_utf16_lossy(&units);
    let trimmed = text.trim_end_matches('\0');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_contract_file(path: &Path) -> Result<Option<BootAssessmentContract>, NodError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(NodError::config(format!(
                "cannot read boot assessment contract {}: {error}",
                path.display()
            )))
        }
    };
    BootAssessmentContract::parse(&bytes, &path.display().to_string()).map(Some)
}

fn read_layout_file(path: &Path) -> Result<Option<DeviceLayoutContract>, NodError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(NodError::gitops(
                nod_domain::boot_assessment::PULL_LAYOUT_INCOMPATIBLE_CODE,
                format!(
                    "cannot read device layout contract {}: {error}",
                    path.display()
                ),
            ))
        }
    };
    DeviceLayoutContract::parse(&bytes, &path.display().to_string()).map(Some)
}

fn mount_sources(mountinfo_path: &Path) -> BTreeMap<String, String> {
    let mut sources = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(mountinfo_path) else {
        return sources;
    };
    for line in raw.lines() {
        let mut parts = line.split(" - ");
        let Some(left) = parts.next() else { continue };
        let Some(right) = parts.next() else { continue };
        let left_fields: Vec<&str> = left.split_whitespace().collect();
        let right_fields: Vec<&str> = right.split_whitespace().collect();
        if left_fields.len() < 5 || right_fields.len() < 2 {
            continue;
        }
        let mount_point = left_fields[4].replace("\\040", " ");
        let source = right_fields[1].replace("\\040", " ");
        sources.entry(mount_point).or_insert(source);
    }
    sources
}

fn label_for_source(by_label_dir: &Path, source: &str) -> Option<String> {
    let source_path = fs::canonicalize(source).unwrap_or_else(|_| PathBuf::from(source));
    let entries = fs::read_dir(by_label_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let label = entry.file_name().to_string_lossy().to_string();
        let target = fs::canonicalize(&path).unwrap_or_else(|_| {
            fs::read_link(&path)
                .map(|link| by_label_dir.join(link))
                .unwrap_or(path.clone())
        });
        if target == source_path {
            return Some(label);
        }
    }
    None
}

#[async_trait]
impl BootLoaderPort for LocalBootLoader {
    async fn snapshot(&self) -> Result<BootLoaderSnapshot, NodError> {
        let booted_closure = closure_target(&self.booted_system);
        let profile_closure = closure_target(&self.profile_path);
        let entries = read_entries(&self.entries_dir)?;
        let loader_boot_count_path = read_efi_var(&self.efi_var);
        let booted_bootspec = booted_closure
            .as_deref()
            .and_then(|closure| read_bootspec(Path::new(closure)));
        let current_bootspec = profile_closure
            .as_deref()
            .and_then(|closure| read_bootspec(Path::new(closure)));
        Ok(BootLoaderSnapshot {
            booted_closure,
            profile_closure,
            entries,
            loader_boot_count_path,
            booted_bootspec,
            current_bootspec,
        })
    }

    async fn contract(
        &self,
        closure: Option<&str>,
    ) -> Result<Option<BootAssessmentContract>, NodError> {
        let root = closure
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/run/current-system"));
        read_contract_file(&root.join("etc/nod/boot-assessment.json"))
    }

    async fn device_layout(&self, closure: &str) -> Result<Option<DeviceLayoutContract>, NodError> {
        read_layout_file(&Path::new(closure).join("etc/nod/device-layout.json"))
    }

    async fn mounted_layout(&self) -> Result<MountedLayout, NodError> {
        let sources = mount_sources(&self.mountinfo_path);
        let root_label = sources
            .get("/")
            .and_then(|source| label_for_source(&self.by_label_dir, source));
        let esp_label = sources
            .get("/boot")
            .and_then(|source| label_for_source(&self.by_label_dir, source));
        Ok(MountedLayout {
            root_label,
            esp_label,
        })
    }

    async fn lock_deployment(&self) -> Result<Option<Box<dyn BootDeploymentLock>>, NodError> {
        match host_lock::try_acquire_local(&self.lock_path) {
            Ok(guard) => Ok(Some(Box::new(LocalBootDeploymentLock { _guard: guard }))),
            Err(host_lock::LocalLockError::Busy) => {
                Err(host_lock::host_busy_error("local boot assessment"))
            }
            Err(host_lock::LocalLockError::Io(error)) => Err(NodError::config(format!(
                "cannot acquire deployment lock {}: {error}",
                self.lock_path.display()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn write_efi_var(path: &Path, value: &str) {
        let mut bytes = vec![7u8, 0, 0, 0];
        for unit in value.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn reads_booted_profile_entries_efivar_and_bootspecs() {
        let dir = tempfile::tempdir().unwrap();
        let booted_store = dir.path().join("store/booted-system");
        let profile_store = dir.path().join("store/current-system");
        fs::create_dir_all(&booted_store).unwrap();
        fs::create_dir_all(&profile_store).unwrap();
        fs::write(
            booted_store.join("boot.json"),
            r#"{"org.nixos.bootspec.v1":{"kernel":"/nix/store/k1","initrd":"/nix/store/i1","kernelParams":["quiet"]}}"#,
        )
        .unwrap();
        fs::write(
            profile_store.join("boot.json"),
            r#"{"org.nixos.bootspec.v1":{"kernel":"/nix/store/k2","initrd":"/nix/store/i1","kernelParams":["quiet"]}}"#,
        )
        .unwrap();
        let booted_link = dir.path().join("booted-system");
        symlink(&booted_store, &booted_link).unwrap();
        let profile_link = dir.path().join("profiles/system");
        fs::create_dir_all(profile_link.parent().unwrap()).unwrap();
        symlink(&profile_store, &profile_link).unwrap();

        let entries_dir = dir.path().join("entries");
        fs::create_dir_all(&entries_dir).unwrap();
        fs::write(
            entries_dir.join("nixos-aaaa+2.conf"),
            format!(
                "title NixOS\nlinux /bzImage\ninitrd /initrd\noptions init={}/init quiet\n",
                booted_store.display()
            ),
        )
        .unwrap();
        fs::write(
            entries_dir.join("nixos-bbbb-2.conf"),
            format!(
                "title NixOS\noptions quiet init={}/init\n",
                profile_store.display()
            ),
        )
        .unwrap();
        fs::write(entries_dir.join("other.conf"), "title Other\n").unwrap();

        let efi_var = dir.path().join("efivar");
        write_efi_var(&efi_var, "\\loader\\entries\\nixos-aaaa+2.conf");

        let loader = LocalBootLoader::with_paths(
            booted_link,
            profile_link,
            entries_dir,
            efi_var,
            dir.path().join("mountinfo"),
            dir.path().join("by-label"),
            dir.path().join("deploy.lock"),
        );
        let snapshot = loader.snapshot().await.unwrap();
        assert_eq!(
            snapshot.booted_closure.as_deref(),
            Some(booted_store.canonicalize().unwrap().to_str().unwrap())
        );
        assert_eq!(
            snapshot.profile_closure.as_deref(),
            Some(profile_store.canonicalize().unwrap().to_str().unwrap())
        );
        assert_eq!(
            snapshot.loader_boot_count_path.as_deref(),
            Some("\\loader\\entries\\nixos-aaaa+2.conf")
        );
        assert_eq!(snapshot.entries.len(), 2);
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.name == "nixos-aaaa+2.conf"
                && entry.init.as_deref()
                    == Some(format!("{}/init", booted_store.display()).as_str())));
        assert_eq!(
            snapshot.booted_bootspec.as_ref().unwrap().kernel,
            "/nix/store/k1"
        );
        assert_eq!(
            snapshot.current_bootspec.as_ref().unwrap().kernel,
            "/nix/store/k2"
        );
    }

    #[tokio::test]
    async fn reads_contract_layout_and_mounted_labels() {
        let dir = tempfile::tempdir().unwrap();
        let closure = dir.path().join("closure");
        fs::create_dir_all(closure.join("etc/nod")).unwrap();
        fs::write(
            closure.join("etc/nod/boot-assessment.json"),
            r#"{"schema":"nod-boot-assessment/v1","enabled":true,"tries":3,"requiredUnits":["nod-daemon.service"],"settleSecs":30,"rebootAfterBootChange":false}"#,
        )
        .unwrap();
        fs::write(
            closure.join("etc/nod/device-layout.json"),
            r#"{"layoutVersion":1,"espLabel":"NOD-ESP","rootLabel":"nod-root"}"#,
        )
        .unwrap();

        // Mounted layout: / and /boot map to /dev/vda2 and /dev/vda1 whose
        // labels are exposed as by-label symlinks.
        let dev = dir.path().join("dev");
        fs::create_dir_all(dev.join("disk/by-label")).unwrap();
        fs::write(dev.join("vda1"), b"esp").unwrap();
        fs::write(dev.join("vda2"), b"root").unwrap();
        symlink("../../vda1", dev.join("disk/by-label/NOD-ESP")).unwrap();
        symlink("../../vda2", dev.join("disk/by-label/nod-root")).unwrap();
        let mountinfo = dir.path().join("mountinfo");
        fs::write(
            &mountinfo,
            format!(
                "1 0 8:2 / {} rw - ext4 {}/vda2 rw\n2 1 8:1 / {} rw - vfat {}/vda1 rw\n",
                "/",
                dev.display(),
                "/boot",
                dev.display()
            ),
        )
        .unwrap();

        let loader = LocalBootLoader::with_paths(
            dir.path().join("missing-booted"),
            dir.path().join("missing-profile"),
            dir.path().join("missing-entries"),
            dir.path().join("missing-efivar"),
            mountinfo,
            dev.join("disk/by-label"),
            dir.path().join("deploy.lock"),
        );
        let contract = loader
            .contract(Some(closure.to_str().unwrap()))
            .await
            .unwrap()
            .unwrap();
        assert!(contract.enabled);
        assert_eq!(contract.tries, 3);
        let layout = loader
            .device_layout(closure.to_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        layout
            .check_compatible(&loader.mounted_layout().await.unwrap())
            .unwrap();
    }
}
