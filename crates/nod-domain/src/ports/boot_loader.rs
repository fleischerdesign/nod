//! Boot loader and boot assessment environment port (ADR-099).

use async_trait::async_trait;

use crate::boot_assessment::{
    BootAssessmentContract, BootLoaderSnapshot, DeviceLayoutContract, MountedLayout,
};
use crate::errors::NodError;

/// Held deployment-lock guard for the boot assessment reconciler.
pub trait BootDeploymentLock: Send + Sync {}

/// Reads the local boot environment, closure contracts and mounted layout.
#[async_trait]
pub trait BootLoaderPort: Send + Sync {
    /// Reads `/run/booted-system`, the current system profile, loader entries
    /// matched to `init=` and the `LoaderBootCountPath` EFI variable.
    async fn snapshot(&self) -> Result<BootLoaderSnapshot, NodError>;

    /// Reads `/etc/nod/boot-assessment.json` from `/run/current-system` (or an
    /// explicit closure path), returning `None` when the file is absent.
    async fn contract(
        &self,
        closure: Option<&str>,
    ) -> Result<Option<BootAssessmentContract>, NodError>;

    /// Reads `/etc/nod/device-layout.json` from a target closure, returning
    /// `None` when the closure has no layout contract.
    async fn device_layout(&self, closure: &str) -> Result<Option<DeviceLayoutContract>, NodError>;

    /// Reads the filesystem labels of the mounted `/` and `/boot`.
    async fn mounted_layout(&self) -> Result<MountedLayout, NodError>;

    /// Acquires the deployment lock for boot assessment reconciliation.
    async fn lock_deployment(&self) -> Result<Option<Box<dyn BootDeploymentLock>>, NodError> {
        Ok(None)
    }
}
