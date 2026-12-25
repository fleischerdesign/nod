//! Per-campaign shared-state lock (`<state>/shared/build-campaigns/<id>.lock`).

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::state::shared::{ensure_shared_dir, shared_dir};
use nod_domain::build::descriptor::CampaignId;
use nod_domain::build::error::BuildError;
use nod_domain::errors::NodError;
use nod_domain::ports::build::{BuildCampaignLockGuard, BuildCampaignLockPort};

use super::state::BUILD_CAMPAIGNS_DIR;

struct FileCampaignLockGuard {
    _file: File,
}

impl BuildCampaignLockGuard for FileCampaignLockGuard {}

/// Shared-state exclusive per-campaign lock.
#[derive(Debug, Clone)]
pub struct FileBuildCampaignLock {
    state_root: PathBuf,
}

impl FileBuildCampaignLock {
    /// Creates a lock rooted at `<state-root>/shared/build-campaigns`.
    pub fn new(state_root: impl Into<PathBuf>) -> Self {
        Self {
            state_root: state_root.into(),
        }
    }

    /// Lock path for one campaign.
    pub fn lock_path(&self, campaign_id: &CampaignId) -> PathBuf {
        shared_dir(&self.state_root)
            .join(BUILD_CAMPAIGNS_DIR)
            .join(format!("{}.lock", campaign_id.as_str()))
    }
}

#[async_trait]
impl BuildCampaignLockPort for FileBuildCampaignLock {
    async fn lock_campaign(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Box<dyn BuildCampaignLockGuard>, NodError> {
        let directory = shared_dir(&self.state_root).join(BUILD_CAMPAIGNS_DIR);
        ensure_shared_dir(&directory).map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "cannot prepare campaign lock directory {}: {error}",
                directory.display()
            )))
        })?;
        let path = self.lock_path(campaign_id);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o660)
            .open(&path)
            .map_err(|error| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "cannot open campaign lock {}: {error}",
                    path.display()
                )))
            })?;
        // SAFETY: valid open file descriptor; flock only inspects the fd.
        let result = unsafe {
            libc::flock(
                std::os::unix::io::AsRawFd::as_raw_fd(&file),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        };
        if result != 0 {
            return Err(NodError::build(BuildError::LeaseConflict(format!(
                "campaign `{campaign_id}` is locked by another coordinator"
            ))));
        }
        Ok(Box::new(FileCampaignLockGuard { _file: file }))
    }
}

/// Whether a convenience path exists (used by tests/status).
pub fn campaign_lock_path(state_root: &Path, campaign_id: &CampaignId) -> PathBuf {
    FileBuildCampaignLock::new(state_root).lock_path(campaign_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn campaign_lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let lock = FileBuildCampaignLock::new(dir.path());
        let campaign = CampaignId::parse("campaign-1").unwrap();
        let first = lock.lock_campaign(&campaign).await.unwrap();
        let error = match lock.lock_campaign(&campaign).await {
            Ok(_) => panic!("second campaign lock must fail"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            NodError::Build(BuildError::LeaseConflict(_))
        ));
        drop(first);
        // Like `host_lock::tests::local_lock_is_exclusive_and_release_unblocks`,
        // another test thread forking a subprocess can transiently inherit the
        // open file description and delay flock release until the child execs.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match lock.lock_campaign(&campaign).await {
                Ok(guard) => {
                    drop(guard);
                    break;
                }
                Err(_) if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
                Err(error) => panic!("lock released on drop: {error:?}"),
            }
        }
        assert!(campaign_lock_path(dir.path(), &campaign).exists());
    }
}
