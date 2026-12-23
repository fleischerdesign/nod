//! Open secrets backend registry and verification/rekey adapter (ADR-018).
//!
//! Backends are data descriptors (detection paths/globs, secret globs,
//! check/rekey argv templates, environment variable names and settings) loaded
//! from built-ins, `.nod.toml` and provider manifests. The adapter executes
//! descriptors; it contains no closed vendor list.

use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tokio::process::Command;

use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::ports::secret::SecretPort;
use nod_domain::secret::{
    RekeyOptions, RekeyReport, SecretBackendDescriptor, SecretBackendId, SecretCheckReport,
    SecretStatus,
};

use crate::config::toml_config::TomlConfigStore;

/// Built-in descriptors for the common NixOS secret tooling. The domain never
/// knows these names; users can add or override descriptors in configuration
/// and provider manifests.
pub fn builtin_secret_backends() -> Vec<SecretBackendDescriptor> {
    vec![
        SecretBackendDescriptor {
            id: SecretBackendId::parse("sops").expect("valid builtin backend id"),
            detection_paths: vec![".sops.yaml".into(), "secrets".into()],
            secret_globs: vec![
                "secrets/*.yaml".into(),
                "secrets/*.json".into(),
                "secrets/*.env".into(),
                "secrets.yaml".into(),
            ],
            check_command: vec!["sops".into(), "-d".into(), "{file}".into()],
            rekey_command: vec![
                "sops".into(),
                "updatekeys".into(),
                "-y".into(),
                "{file}".into(),
            ],
            env: Vec::new(),
            settings: serde_json::json!({}),
        },
        SecretBackendDescriptor {
            id: SecretBackendId::parse("agenix").expect("valid builtin backend id"),
            detection_paths: vec!["secrets.nix".into(), "secrets".into()],
            secret_globs: vec!["secrets/*.age".into()],
            check_command: vec!["agenix".into(), "-d".into(), "{file}".into()],
            rekey_command: vec!["agenix".into(), "-r".into(), "-i".into(), "{file}".into()],
            env: Vec::new(),
            settings: serde_json::json!({}),
        },
    ]
}

/// Adapter that detects and inspects host secrets using descriptor data.
#[derive(Debug, Default, Clone)]
pub struct PluggableSecretStore {
    extra: Vec<SecretBackendDescriptor>,
}

impl PluggableSecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces descriptors supplied by the composition root/tests.
    pub fn with_descriptors(mut self, descriptors: Vec<SecretBackendDescriptor>) -> Self {
        self.extra = descriptors;
        self
    }

    /// Resolves the effective registry: built-ins, `.nod.toml` descriptors,
    /// provider manifest descriptors, then explicit overrides. Later entries
    /// with the same id replace earlier ones.
    pub fn descriptors_for(
        &self,
        flake_path: &Path,
    ) -> Result<Vec<SecretBackendDescriptor>, NodError> {
        let mut ordered: Vec<SecretBackendDescriptor> = Vec::new();
        let mut index: BTreeMap<SecretBackendId, usize> = BTreeMap::new();
        let mut insert = |descriptor: SecretBackendDescriptor| {
            if let Some(position) = index.get(&descriptor.id) {
                ordered[*position] = descriptor;
            } else {
                index.insert(descriptor.id.clone(), ordered.len());
                ordered.push(descriptor);
            }
        };
        for descriptor in builtin_secret_backends() {
            insert(descriptor);
        }
        let config = TomlConfigStore::new(flake_path)?;
        for descriptor in config.secret_backends()? {
            insert(descriptor);
        }
        for descriptor in provider_manifest_backends(flake_path)? {
            insert(descriptor);
        }
        for descriptor in &self.extra {
            insert(descriptor.clone());
        }
        Ok(ordered)
    }

    /// Detects the first matching backend for the flake.
    pub fn detect_provider(
        flake_path: &Path,
        _host: &HostEntity,
    ) -> Result<SecretBackendId, NodError> {
        let store = Self::new();
        let descriptors = store.descriptors_for(flake_path)?;
        for descriptor in &descriptors {
            if descriptor
                .detection_paths
                .iter()
                .any(|pattern| path_matches(flake_path, pattern))
            {
                return Ok(descriptor.id.clone());
            }
        }
        Ok(SecretBackendId::none())
    }

    /// Finds candidate secret files for a descriptor.
    pub fn find_secret_files(
        flake_path: &Path,
        descriptor: &SecretBackendDescriptor,
    ) -> Vec<PathBuf> {
        let mut files = BTreeSet::new();
        for pattern in &descriptor.secret_globs {
            for relative in matching_paths(flake_path, pattern) {
                let full = flake_path.join(relative);
                if full.is_file() {
                    files.insert(full);
                }
            }
        }
        files.into_iter().collect()
    }
}

fn provider_manifest_backends(flake_path: &Path) -> Result<Vec<SecretBackendDescriptor>, NodError> {
    let providers_dir = flake_path.join("providers");
    if !providers_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let entries = std::fs::read_dir(&providers_dir).map_err(|error| {
        NodError::config(format!(
            "cannot read provider directory {}: {error}",
            providers_dir.display()
        ))
    })?;
    for entry in entries.flatten() {
        let manifest_path = entry.path().join("provider.json");
        if !manifest_path.is_file() {
            continue;
        }
        let raw = std::fs::read_to_string(&manifest_path).map_err(|error| {
            NodError::config(format!(
                "cannot read provider manifest {}: {error}",
                manifest_path.display()
            ))
        })?;
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!(
                "invalid provider manifest {}: {error}",
                manifest_path.display()
            ))
        })?;
        if let Some(backends) = value.get("secret_backends") {
            let descriptors: Vec<SecretBackendDescriptor> =
                serde_json::from_value(backends.clone()).map_err(|error| {
                    NodError::config(format!(
                        "invalid secret_backends in {}: {error}",
                        manifest_path.display()
                    ))
                })?;
            out.extend(descriptors);
        }
    }
    out.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(out)
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star_p: Option<usize> = None;
    let mut star_t = 0;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star_p = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(star) = star_p {
            star_t += 1;
            t = star_t;
            p = star + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn has_glob(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

fn walk_relative(root: &Path, current: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(current) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        out.push(relative);
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if name != ".git" && name != "node_modules" {
                walk_relative(root, &path, out);
            }
        }
    }
}

fn matching_paths(flake_path: &Path, pattern: &str) -> Vec<String> {
    if !has_glob(pattern) {
        return flake_path
            .join(pattern)
            .exists()
            .then(|| pattern.to_string())
            .into_iter()
            .collect();
    }
    let base = pattern
        .split(['*', '?'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let walk_root = if base.is_empty() {
        flake_path.to_path_buf()
    } else {
        flake_path.join(base)
    };
    if !walk_root.exists() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    walk_relative(flake_path, &walk_root, &mut paths);
    paths
        .into_iter()
        .filter(|path| glob_match(pattern, path))
        .collect()
}

fn path_matches(flake_path: &Path, pattern: &str) -> bool {
    !matching_paths(flake_path, pattern).is_empty()
}

fn expand_command(template: &[String], file: &Path) -> Vec<String> {
    let path = file.to_string_lossy().to_string();
    template
        .iter()
        .map(|part| part.replace("{file}", &path))
        .collect()
}

async fn run_descriptor_command(
    argv: &[String],
    env_names: &[String],
) -> Result<(bool, Option<String>), NodError> {
    if argv.is_empty() {
        return Ok((true, None));
    }
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    for name in env_names {
        if let Ok(value) = std::env::var(name) {
            command.env(name, value);
        }
    }
    let output = command.output().await.map_err(|error| {
        NodError::config(format!(
            "failed to run secret backend command `{}`: {error}",
            argv[0]
        ))
    })?;
    if output.status.success() {
        Ok((true, None))
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Ok((
            false,
            Some(if stderr.is_empty() {
                format!("command `{}` failed", argv[0])
            } else {
                stderr
            }),
        ))
    }
}

#[async_trait]
impl SecretPort for PluggableSecretStore {
    async fn check_secrets(
        &self,
        host: &HostEntity,
        flake_path: &Path,
    ) -> Result<SecretCheckReport, NodError> {
        let descriptors = self.descriptors_for(flake_path)?;
        let Some(descriptor) = descriptors.iter().find(|descriptor| {
            descriptor
                .detection_paths
                .iter()
                .any(|pattern| path_matches(flake_path, pattern))
        }) else {
            return Ok(SecretCheckReport {
                host_name: host.name.clone(),
                provider: SecretBackendId::none(),
                secrets_count: 0,
                valid: true,
                details: Vec::new(),
            });
        };

        let files = Self::find_secret_files(flake_path, descriptor);
        let mut details = Vec::with_capacity(files.len());
        let mut all_valid = true;

        for file in &files {
            let argv = expand_command(&descriptor.check_command, file);
            let (decryptable, error) = run_descriptor_command(&argv, &descriptor.env).await?;
            if !decryptable {
                all_valid = false;
            }
            details.push(SecretStatus {
                name: file
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
                path: file.clone(),
                decryptable,
                recipient_matched: true,
                error,
            });
        }

        Ok(SecretCheckReport {
            host_name: host.name.clone(),
            provider: descriptor.id.clone(),
            secrets_count: details.len(),
            valid: all_valid,
            details,
        })
    }

    async fn rekey_secrets(
        &self,
        host: &HostEntity,
        flake_path: &Path,
        options: &RekeyOptions,
    ) -> Result<RekeyReport, NodError> {
        let descriptors = self.descriptors_for(flake_path)?;
        let Some(descriptor) = descriptors.iter().find(|descriptor| {
            descriptor
                .detection_paths
                .iter()
                .any(|pattern| path_matches(flake_path, pattern))
        }) else {
            return Ok(RekeyReport {
                host_name: host.name.clone(),
                provider: SecretBackendId::none(),
                files_rekeyed: Vec::new(),
                ok: true,
                error: None,
            });
        };
        if descriptor.rekey_command.is_empty() {
            return Ok(RekeyReport {
                host_name: host.name.clone(),
                provider: descriptor.id.clone(),
                files_rekeyed: Vec::new(),
                ok: false,
                error: Some(format!(
                    "secret backend `{}` does not declare a rekey command",
                    descriptor.id
                )),
            });
        }

        let files = Self::find_secret_files(flake_path, descriptor);
        let mut rekeyed = Vec::new();
        for file in &files {
            if options.dry_run {
                rekeyed.push(file.clone());
                continue;
            }
            if options.backup {
                let backup = file.with_extension("bak");
                let _ = std::fs::copy(file, backup);
            }
            let argv = expand_command(&descriptor.rekey_command, file);
            let (success, error) = run_descriptor_command(&argv, &descriptor.env).await?;
            if success {
                rekeyed.push(file.clone());
            } else {
                return Ok(RekeyReport {
                    host_name: host.name.clone(),
                    provider: descriptor.id.clone(),
                    files_rekeyed: rekeyed,
                    ok: false,
                    error,
                });
            }
        }
        Ok(RekeyReport {
            host_name: host.name.clone(),
            provider: descriptor.id.clone(),
            files_rekeyed: rekeyed,
            ok: true,
            error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_backend_detects_none_and_is_valid() {
        let temp = tempfile::tempdir().unwrap();
        let host = HostEntity::new("yorke", "127.0.0.1", true);
        let store = PluggableSecretStore::new();
        let report = store.check_secrets(&host, temp.path()).await.unwrap();
        assert!(report.provider.is_none());
        assert_eq!(report.secrets_count, 0);
        assert!(report.valid);
    }

    #[tokio::test]
    async fn builtin_descriptor_detects_sops_and_lists_secret_globs() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("secrets")).unwrap();
        std::fs::write(temp.path().join(".sops.yaml"), "keys: []").unwrap();
        std::fs::write(temp.path().join("secrets/app.yaml"), "secret: x").unwrap();
        let host = HostEntity::new("yorke", "127.0.0.1", true);
        let provider = PluggableSecretStore::detect_provider(temp.path(), &host).unwrap();
        assert_eq!(provider.as_str(), "sops");
        let descriptors = PluggableSecretStore::new()
            .descriptors_for(temp.path())
            .unwrap();
        let sops = descriptors
            .iter()
            .find(|descriptor| descriptor.id.as_str() == "sops")
            .unwrap();
        let files = PluggableSecretStore::find_secret_files(temp.path(), sops);
        assert!(files.iter().any(|file| file.ends_with("secrets/app.yaml")));
    }

    #[tokio::test]
    async fn custom_backend_is_loaded_from_config_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join(".nod.toml"),
            r#"
[secrets.backends.vault]
detection_paths = ["vault.hcl"]
secret_globs = ["vault/*.enc"]
check_command = ["true"]
rekey_command = ["true"]
"#,
        )
        .unwrap();
        std::fs::write(temp.path().join("vault.hcl"), "").unwrap();
        std::fs::create_dir_all(temp.path().join("vault")).unwrap();
        std::fs::write(temp.path().join("vault/a.enc"), "x").unwrap();
        let host = HostEntity::new("yorke", "127.0.0.1", true);
        let provider = PluggableSecretStore::detect_provider(temp.path(), &host).unwrap();
        assert_eq!(provider.as_str(), "vault");
        let report = PluggableSecretStore::new()
            .check_secrets(&host, temp.path())
            .await
            .unwrap();
        assert_eq!(report.provider.as_str(), "vault");
        assert_eq!(report.secrets_count, 1);
        assert!(report.valid);
    }

    #[tokio::test]
    async fn provider_manifest_backends_are_loaded() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("providers/custom")).unwrap();
        std::fs::write(
            temp.path().join("providers/custom/provider.json"),
            r#"{"secret_backends":[{"id":"custom-secret","detection_paths":["custom.toml"],"secret_globs":["custom/*.txt"],"check_command":["/bin/true"],"rekey_command":["/bin/true"]}]}"#,
        )
        .unwrap();
        std::fs::write(temp.path().join("custom.toml"), "").unwrap();
        let host = HostEntity::new("yorke", "127.0.0.1", true);
        let provider = PluggableSecretStore::detect_provider(temp.path(), &host).unwrap();
        assert_eq!(provider.as_str(), "custom-secret");
    }
}
