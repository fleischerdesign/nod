//! Rolling a host back to its previous generation without a flake.
//!
//! `nixos-rebuild --rollback switch` looks like the obvious answer and is the
//! wrong one on a flake system: `nixos-rebuild` resolves the default flake at
//! `/etc/nixos` and evaluates `nixosConfigurations.<hostname>` before it
//! considers the rollback. On a host whose flake lives anywhere else - or
//! nowhere, because the closure was copied in - the command fails with
//! `getting the HEAD of the Git tree '/etc/nixos' failed` and the host is left
//! on the generation the rollback was supposed to leave.
//!
//! A rollback needs no flake at all. The generations are on disk: switch to the
//! one before the current, and point the profile at it so a reboot does not
//! undo the rollback.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nod_domain::errors::NodError;

/// A resolved previous-generation rollback target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackTarget {
    /// Generation number selected for rollback.
    pub generation: u32,
    /// Canonical closure path of that generation.
    pub closure: String,
}

/// Resolves the generation a rollback should activate.
///
/// The profile symlink identifies the current generation; when
/// `/run/current-system` diverges from the profile, the older of the two
/// observed generations is selected so a half-finished activation/rollback can
/// be reconciled without skipping another generation. The generation list is
/// ordered numerically rather than by target path, so duplicated closure
/// paths (for example rebuilding the same closure) still pick the right
/// predecessor.
pub fn previous_generation(
    profile_path: &Path,
    current_system_path: Option<&Path>,
) -> Result<RollbackTarget, NodError> {
    let parent = profile_path.parent().ok_or_else(|| {
        NodError::rollback_failure(format!(
            "profile path {} has no parent directory",
            profile_path.display()
        ))
    })?;
    let profile_target = fs::canonicalize(profile_path).map_err(|error| {
        NodError::rollback_failure(format!(
            "cannot resolve profile {}: {error}",
            profile_path.display()
        ))
    })?;
    let profile_link = fs::read_link(profile_path).ok();
    let mut entries = BTreeMap::<u32, PathBuf>::new();
    let read_dir = fs::read_dir(parent).map_err(|error| {
        NodError::rollback_failure(format!(
            "cannot read profile directory {}: {error}",
            parent.display()
        ))
    })?;
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(number) = name
            .strip_prefix("system-")
            .and_then(|rest| rest.strip_suffix("-link"))
            .and_then(|digits| digits.parse::<u32>().ok())
        else {
            continue;
        };
        if let Ok(target) = fs::canonicalize(entry.path()) {
            entries.insert(number, target);
        }
    }
    let generation_from_link = profile_link.as_deref().and_then(|link| {
        let name = link.file_name()?.to_str()?;
        name.strip_prefix("system-")
            .and_then(|rest| rest.strip_suffix("-link"))
            .and_then(|digits| digits.parse::<u32>().ok())
    });
    let current_generation = generation_from_link
        .filter(|generation| {
            entries
                .get(generation)
                .is_some_and(|target| target == &profile_target)
        })
        .or_else(|| {
            entries
                .iter()
                .rev()
                .find(|(_, target)| *target == &profile_target)
                .map(|(generation, _)| *generation)
        })
        .ok_or_else(|| {
            NodError::rollback_failure(format!(
                "cannot locate the current generation for profile {}",
                profile_path.display()
            ))
        })?;
    let current_system = current_system_path.and_then(|path| fs::canonicalize(path).ok());
    let divergent_generation = current_system
        .as_ref()
        .filter(|target| *target != &profile_target)
        .and_then(|target| {
            entries
                .iter()
                .find(|(_, candidate)| *candidate == target)
                .map(|(generation, _)| *generation)
        });
    let (generation, closure) = if let Some(divergent) = divergent_generation {
        // With profile and /run/current-system split, settle on the older of
        // the two observed generations (the one active before the disrupted
        // deployment). If the profile itself is the older one, keep it.
        let selected = divergent.min(current_generation);
        (
            selected,
            entries
                .get(&selected)
                .expect("generation was found")
                .clone(),
        )
    } else {
        entries
            .range(..current_generation)
            .next_back()
            .map(|(generation, target)| (*generation, target.clone()))
            .ok_or_else(|| {
                NodError::rollback_failure(format!(
                    "no previous generation before system-{current_generation} in {}",
                    parent.display()
                ))
            })?
    };
    Ok(RollbackTarget {
        generation,
        closure: closure.display().to_string(),
    })
}

/// Shell script that activates the previous system generation.
///
/// It resolves the current generation through the `system` profile, walks the
/// `system-*-link` entries in version order, and keeps the one immediately
/// before the current. That handles gaps in generation numbers, which a
/// `N-1` guess does not.
pub const ROLLBACK_SCRIPT: &str = r#"set -eu
current=$(readlink -f /nix/var/nix/profiles/system)
previous=
for link in $(ls -1d /nix/var/nix/profiles/system-*-link 2>/dev/null | sort -V); do
  target=$(readlink -f "$link")
  [ "$target" = "$current" ] && break
  previous=$target
done
if [ -z "$previous" ]; then
  echo "nod: no previous generation to roll back to" >&2
  exit 1
fi
if [ "$(id -u)" -eq 0 ]; then
  nix-env -p /nix/var/nix/profiles/system --set "$previous"
else
  sudo nix-env -p /nix/var/nix/profiles/system --set "$previous"
fi
exec "$previous/bin/switch-to-configuration" switch
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rollback_does_not_consult_a_flake() {
        // The regression this module exists for: `nixos-rebuild` evaluates
        // `/etc/nixos` and fails before the rollback happens.
        assert!(!ROLLBACK_SCRIPT.contains("nixos-rebuild"));
    }

    #[test]
    fn the_rollback_switches_to_a_generation_and_pins_the_profile() {
        assert!(ROLLBACK_SCRIPT.contains("switch-to-configuration"));
        assert!(ROLLBACK_SCRIPT.contains("nix-env -p /nix/var/nix/profiles/system --set"));
        assert!(ROLLBACK_SCRIPT.contains("system-*-link"));
    }

    #[test]
    fn a_missing_previous_generation_is_an_error_not_a_no_op() {
        assert!(ROLLBACK_SCRIPT.contains("no previous generation"));
        assert!(ROLLBACK_SCRIPT.contains("exit 1"));
    }

    #[test]
    fn previous_generation_orders_by_generation_number_not_target_path() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        std::os::unix::fs::symlink(&old, profiles.join("system-10-link")).unwrap();
        std::os::unix::fs::symlink(&new, profiles.join("system-11-link")).unwrap();
        // Rebuilding the old closure as generation 12 must still roll back to
        // generation 11, not find generation 10 first by target path.
        std::os::unix::fs::symlink(&old, profiles.join("system-12-link")).unwrap();
        let profile = profiles.join("system");
        std::os::unix::fs::symlink("system-12-link", &profile).unwrap();
        let current = dir.path().join("current-system");
        std::os::unix::fs::symlink(fs::canonicalize(&old).unwrap(), &current).unwrap();
        let target = previous_generation(&profile, Some(&current)).unwrap();
        assert_eq!(target.generation, 11);
        assert_eq!(
            target.closure,
            fs::canonicalize(&new).unwrap().display().to_string()
        );
    }

    #[test]
    fn previous_generation_selects_the_older_generation_when_links_split() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        std::os::unix::fs::symlink(&old, profiles.join("system-1-link")).unwrap();
        std::os::unix::fs::symlink(&new, profiles.join("system-2-link")).unwrap();
        let profile = profiles.join("system");
        // Accidental rollback reset profile to old while current-system ran new.
        std::os::unix::fs::symlink("system-1-link", &profile).unwrap();
        let current = dir.path().join("current-system");
        std::os::unix::fs::symlink(fs::canonicalize(&new).unwrap(), &current).unwrap();
        let target = previous_generation(&profile, Some(&current)).unwrap();
        assert_eq!(target.generation, 1);
        assert_eq!(
            target.closure,
            fs::canonicalize(&old).unwrap().display().to_string()
        );
    }

    #[test]
    fn previous_generation_fails_without_a_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let only = dir.path().join("only");
        fs::create_dir_all(&only).unwrap();
        std::os::unix::fs::symlink(&only, profiles.join("system-1-link")).unwrap();
        let profile = profiles.join("system");
        std::os::unix::fs::symlink("system-1-link", &profile).unwrap();
        let error = previous_generation(&profile, None).unwrap_err();
        assert!(matches!(error, NodError::Deployment { .. }), "{error:?}");
    }
}
