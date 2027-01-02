//! Governance policy file loading (H2).

use std::path::{Path, PathBuf};

use crate::config::toml_config::effective_policy;
use nod_domain::errors::NodError;
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::ports::policy_loader::PolicyLoaderPort;

/// Fixed production path of the mandatory system policy.
pub const SYSTEM_POLICY_PATH: &str = "/etc/nod/policy.toml";

/// Reads and validates a TOML policy file.
pub fn load_policy(path: &Path) -> Result<PolicyDocument, NodError> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        NodError::config(format!(
            "cannot read policy file {}: {error}",
            path.display()
        ))
    })?;
    PolicyDocument::from_toml_str(&raw)
        .map_err(|error| NodError::config(format!("policy file {}: {}", path.display(), error)))
}

/// Loads the system policy when present and the local policy, deduplicating
/// when both resolve to the same canonical file.
pub fn load_policy_set_with_paths(
    local_path: Option<&Path>,
    system_path: &Path,
) -> Result<PolicySet, NodError> {
    let system = match std::fs::metadata(system_path) {
        Ok(_) => Some(load_policy(system_path)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(NodError::config(format!(
                "cannot read system policy file {}: {error}",
                system_path.display()
            )))
        }
    };

    let local = match local_path {
        Some(path) if !same_policy_file(path, system_path) => Some(load_policy(path)?),
        _ => None,
    };
    Ok(PolicySet::new(system, local))
}

/// True when the local path resolves to the same file as the system policy,
/// or is a byte-identical copy of it (the NixOS module installs a 0644 copy
/// while the daemon flag still points at the store path).
fn same_policy_file(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    if let (Ok(left), Ok(right)) = (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        if left == right {
            return true;
        }
    }
    match (std::fs::read(left), std::fs::read(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// File-backed policy loader with the production system path.
#[derive(Debug, Clone)]
pub struct FilePolicyLoader {
    cli_policy: Option<PathBuf>,
    search_start: PathBuf,
    system_path: PathBuf,
}

impl FilePolicyLoader {
    /// Builds a loader for the CLI/local policy source and system path.
    pub fn new(cli_policy: Option<&Path>, search_start: &Path) -> Self {
        Self::with_system_path(cli_policy, search_start, SYSTEM_POLICY_PATH)
    }

    /// Builds a loader with an injectable system policy path (tests).
    pub fn with_system_path(
        cli_policy: Option<&Path>,
        search_start: &Path,
        system_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            cli_policy: cli_policy.map(Path::to_path_buf),
            search_start: search_start.to_path_buf(),
            system_path: system_path.into(),
        }
    }

    /// The configured system policy path.
    pub fn system_path(&self) -> &Path {
        &self.system_path
    }
}

impl PolicyLoaderPort for FilePolicyLoader {
    fn load(&self) -> Result<PolicySet, NodError> {
        let local_path = effective_policy(self.cli_policy.as_deref(), &self.search_start)?;
        load_policy_set_with_paths(local_path.as_deref(), &self.system_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn system_and_local_compose_and_same_path_is_deduplicated() {
        let dir = tempdir().unwrap();
        let system_path = dir.path().join("system.toml");
        let local_path = dir.path().join("local.toml");
        std::fs::write(
            &system_path,
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"sys\"\nactors = [\"*\"]\ncapabilities = [\"fleet_status\"]\neffect = \"allow\"\n",
        )
        .unwrap();
        std::fs::write(&local_path, "version = 1\ndefault = \"allow\"\n").unwrap();
        let set = load_policy_set_with_paths(Some(&local_path), &system_path).unwrap();
        assert!(set.system.is_some());
        assert!(set.local.is_some());

        let deduped = load_policy_set_with_paths(Some(&system_path), &system_path).unwrap();
        assert!(deduped.system.is_some());
        assert!(deduped.local.is_none());

        // A byte-identical copy (as installed by environment.etc) is also
        // deduplicated so the same document is not applied twice.
        let copy_path = dir.path().join("etc-policy.toml");
        std::fs::copy(&system_path, &copy_path).unwrap();
        let copied = load_policy_set_with_paths(Some(&copy_path), &system_path).unwrap();
        assert!(copied.system.is_some());
        assert!(copied.local.is_none());
    }

    #[test]
    fn invalid_system_policy_fails_closed() {
        let dir = tempdir().unwrap();
        let system_path = dir.path().join("system.toml");
        std::fs::write(&system_path, "version = 99\n").unwrap();
        let error = load_policy_set_with_paths(None, &system_path).unwrap_err();
        assert!(error.to_string().contains("system.toml"));
    }

    #[test]
    fn system_baseline_narrows_local_policy() {
        let dir = tempdir().unwrap();
        let system_path = dir.path().join("system.toml");
        let local_path = dir.path().join("local.toml");
        std::fs::write(
            &system_path,
            "version = 1\ndefault = \"allow\"\n[[rules]]\nid = \"sys-deny\"\nactors = [\"*\"]\ncapabilities = [\"sync_apply\"]\neffect = \"deny\"\n",
        )
        .unwrap();
        std::fs::write(
            &local_path,
            "version = 1\ndefault = \"allow\"\n[[rules]]\nid = \"local-allow\"\nactors = [\"*\"]\ncapabilities = [\"sync_apply\"]\neffect = \"allow\"\n",
        )
        .unwrap();
        let set = load_policy_set_with_paths(Some(&local_path), &system_path).unwrap();
        let actor = nod_domain::actor::Actor::default();
        let decision = set.evaluate_unscoped(&actor, "sync_apply", nod_domain::time::now());
        assert!(matches!(
            decision,
            nod_domain::governance::PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn missing_system_policy_is_absent_and_local_still_loads() {
        let dir = tempdir().unwrap();
        let system_path = dir.path().join("missing.toml");
        let local_path = dir.path().join("local.toml");
        std::fs::write(&local_path, "version = 1\ndefault = \"allow\"\n").unwrap();
        let set = load_policy_set_with_paths(Some(&local_path), &system_path).unwrap();
        assert!(set.system.is_none());
        assert!(set.local.is_some());
    }

    #[test]
    fn policy_v2_toml_parses_golden_rules_and_v1_fails_closed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.toml");
        std::fs::write(
            &path,
            "version = 2\ndefault = \"deny\"\napprovers = [\"user:alice\"]\n[[rules]]\nid = \"paths\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\noption_paths = [\"boot.*\", \"services.\\\"nginx*\\\"\"]\nsurfaces = [\"nixos\"]\n",
        )
        .unwrap();
        let document = load_policy(&path).unwrap();
        assert_eq!(document.version, 2);
        assert_eq!(document.rules[0].option_paths.len(), 2);
        assert_eq!(document.rules[0].surfaces, vec!["nixos".to_string()]);

        std::fs::write(
            &path,
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"paths\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"boot.*\"]\n",
        )
        .unwrap();
        assert!(load_policy(&path).is_err());

        std::fs::write(
            &path,
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"paths\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = []\n",
        )
        .unwrap();
        assert!(load_policy(&path).is_err());
    }
}
