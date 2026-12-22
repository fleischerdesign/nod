//! File-backed approval store with an exclusive file lock (P1).
//!
//! Approvals live in `<state-dir>/approvals.json` (versioned, atomic replace,
//! mode 0644 so operators can inspect them). Consumption holds a blocking
//! `flock` on `<state-dir>/approvals.lock` across read/validate/claim/write so
//! two concurrent operations can never reuse one approval.

use async_trait::async_trait;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::errors::NodError;
use crate::domain::ports::approval_store::{
    validate_approval, Approval, ApprovalCheck, ApprovalError, ApprovalStorePort,
};

/// On-disk approvals document version.
pub const APPROVALS_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalFile {
    version: u32,
    approvals: Vec<Approval>,
}

/// Stores approvals in a shared state directory.
#[derive(Debug, Clone)]
pub struct FileApprovalStore {
    path: PathBuf,
    lock_path: PathBuf,
}

impl FileApprovalStore {
    /// Builds a store rooted at `state_dir` (`approvals.json`).
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let state_dir = state_dir.as_ref();
        Self {
            path: state_dir.join("approvals.json"),
            lock_path: state_dir.join("approvals.lock"),
        }
    }

    /// Builds a store at an explicit `approvals.json` path.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let lock_path = path.with_extension("lock");
        Self { path, lock_path }
    }

    /// The approvals document path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn ensure_parent(&self) -> Result<(), NodError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            NodError::config(format!(
                "cannot create approval state dir {}: {error}",
                parent.display()
            ))
        })
    }

    fn lock(&self) -> Result<File, NodError> {
        self.ensure_parent()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_path)
            .map_err(|error| {
                NodError::config(format!(
                    "cannot open approval lock {}: {error}",
                    self.lock_path.display()
                ))
            })?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            return Err(NodError::config(format!(
                "cannot lock approvals {}: {error}",
                self.lock_path.display()
            )));
        }
        Ok(file)
    }

    fn read_unlocked(&self) -> Result<Vec<Approval>, NodError> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&self.path).map_err(|error| {
            NodError::config(format!(
                "cannot read approvals {}: {error}",
                self.path.display()
            ))
        })?;
        let parsed: ApprovalFile = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!(
                "corrupt approvals {}: {error}",
                self.path.display()
            ))
        })?;
        if parsed.version != APPROVALS_FORMAT_VERSION {
            return Err(NodError::config(format!(
                "unsupported approvals version {} in {} (expected {})",
                parsed.version,
                self.path.display(),
                APPROVALS_FORMAT_VERSION
            )));
        }
        Ok(parsed.approvals)
    }

    fn write_unlocked(&self, approvals: Vec<Approval>) -> Result<(), NodError> {
        self.ensure_parent()?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let document = ApprovalFile {
            version: APPROVALS_FORMAT_VERSION,
            approvals,
        };
        let raw = serde_json::to_vec_pretty(&document)
            .map_err(|error| NodError::config(format!("cannot serialize approvals: {error}")))?;
        let temp = parent.join(format!(
            ".approvals.json.tmp-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        if let Err(error) = fs::write(&temp, &raw) {
            let _ = fs::remove_file(&temp);
            return Err(NodError::config(format!(
                "cannot write approvals {}: {error}",
                self.path.display()
            )));
        }
        if let Err(error) = fs::set_permissions(&temp, fs::Permissions::from_mode(0o644)) {
            let _ = fs::remove_file(&temp);
            return Err(NodError::config(format!(
                "cannot make approvals readable {}: {error}",
                self.path.display()
            )));
        }
        if let Err(error) = fs::rename(&temp, &self.path) {
            let _ = fs::remove_file(&temp);
            return Err(NodError::config(format!(
                "cannot replace approvals {}: {error}",
                self.path.display()
            )));
        }
        Ok(())
    }

    fn create_sync(&self, approval: Approval) -> Result<(), NodError> {
        let _lock = self.lock()?;
        let mut approvals = self.read_unlocked()?;
        if approvals.iter().any(|existing| existing.id == approval.id) {
            return Err(NodError::config(format!(
                "approval '{}' already exists",
                approval.id
            )));
        }
        approvals.push(approval);
        self.write_unlocked(approvals)
    }

    fn consume_sync(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
        let _lock = self
            .lock()
            .map_err(|error| ApprovalError::Io(error.to_string()))?;
        let mut approvals = self
            .read_unlocked()
            .map_err(|error| ApprovalError::Io(error.to_string()))?;
        let index = approvals
            .iter()
            .position(|approval| approval.id == check.approval_id)
            .ok_or_else(|| ApprovalError::NotFound(check.approval_id.to_string()))?;
        validate_approval(&approvals[index], &check)?;
        approvals[index].used_at = Some(check.now);
        let consumed = approvals[index].clone();
        self.write_unlocked(approvals)
            .map_err(|error| ApprovalError::Io(error.to_string()))?;
        Ok(consumed)
    }

    fn list_sync(&self) -> Result<Vec<Approval>, NodError> {
        let _lock = self.lock()?;
        self.read_unlocked()
    }
}

#[async_trait]
impl ApprovalStorePort for FileApprovalStore {
    async fn create(&self, approval: Approval) -> Result<(), NodError> {
        self.create_sync(approval)
    }

    async fn consume(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
        self.consume_sync(check)
    }

    async fn list(&self) -> Result<Vec<Approval>, NodError> {
        self.list_sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::actor::Actor;
    use crate::domain::time::from_unix_secs;
    use tempfile::tempdir;

    fn actor(uid: u32, user: &str) -> Actor {
        Actor {
            uid,
            user: user.to_string(),
            groups: Vec::new(),
        }
    }

    fn approval(capability: &str, plan_hash: Option<&str>) -> Approval {
        Approval {
            id: Uuid::new_v4(),
            capability: capability.to_string(),
            plan_hash: plan_hash.map(str::to_string),
            created_by: actor(1000, "alice"),
            created_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_900),
            used_at: None,
        }
    }

    fn check(approval: &Approval) -> ApprovalCheck {
        ApprovalCheck {
            approval_id: approval.id,
            capability: approval.capability.clone(),
            plan_hash: approval.plan_hash.clone(),
            requester: actor(1001, "bob"),
            approvers: vec!["user:alice".into()],
            now: from_unix_secs(1_700_000_100),
        }
    }

    #[tokio::test]
    async fn create_list_and_consume_round_trip() {
        let dir = tempdir().unwrap();
        let store = FileApprovalStore::new(dir.path());
        let approval = approval("deploy_apply", Some("sha256:abc"));
        store.create(approval.clone()).await.unwrap();

        let listed = store.list().await.unwrap();
        assert_eq!(listed, vec![approval.clone()]);

        let consumed = store.consume(check(&approval)).await.unwrap();
        assert_eq!(consumed.used_at, Some(from_unix_secs(1_700_000_100)));
        assert_eq!(
            store.consume(check(&approval)).await.unwrap_err(),
            ApprovalError::Used
        );

        let raw = fs::read_to_string(store.path()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["version"], 1);
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[tokio::test]
    async fn expiry_wrong_plan_and_self_approval_do_not_consume() {
        let dir = tempdir().unwrap();
        let store = FileApprovalStore::new(dir.path());
        let approval = approval("deploy_apply", Some("sha256:abc"));
        store.create(approval.clone()).await.unwrap();

        let mut expired = check(&approval);
        expired.now = approval.expires_at;
        assert_eq!(
            store.consume(expired).await.unwrap_err(),
            ApprovalError::Expired
        );

        let mut wrong_plan = check(&approval);
        wrong_plan.plan_hash = Some("sha256:other".into());
        assert!(matches!(
            store.consume(wrong_plan).await.unwrap_err(),
            ApprovalError::PlanMismatch { .. }
        ));

        let mut self_approval = check(&approval);
        self_approval.requester = actor(1000, "alice");
        assert!(matches!(
            store.consume(self_approval).await.unwrap_err(),
            ApprovalError::SelfApproval(_)
        ));

        // Still unused after failed validations.
        assert!(store.list().await.unwrap()[0].used_at.is_none());
    }

    #[tokio::test]
    async fn concurrent_consume_only_succeeds_once() {
        let dir = tempdir().unwrap();
        let store = std::sync::Arc::new(FileApprovalStore::new(dir.path()));
        let approval = approval("deploy_apply", Some("sha256:abc"));
        store.create(approval.clone()).await.unwrap();

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let approval = approval.clone();
            tasks.push(tokio::spawn(async move {
                store.consume(check(&approval)).await
            }));
        }
        let mut successes = 0;
        let mut used = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => successes += 1,
                Err(ApprovalError::Used) => used += 1,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert_eq!(successes, 1);
        assert_eq!(used, 7);
    }

    #[tokio::test]
    async fn corrupt_or_unsupported_file_is_a_config_error() {
        let dir = tempdir().unwrap();
        let store = FileApprovalStore::new(dir.path());
        fs::write(store.path(), r#"{"version":9,"approvals":[]}"#).unwrap();
        let error = store.list().await.unwrap_err();
        assert!(matches!(error, NodError::Config { .. }));
    }
}
