//! File-backed approval stores (P1 + H3).
//!
//! The daemon-private store lives at `<state-dir>/private/approvals.json`
//! (version 2, mode `0600`, daemon single writer, atomic replace). It holds
//! both approvals and pending approval requests. On daemon start, a legacy
//! `<state-dir>/approvals.json` (or standalone `<state-dir>/shared/approvals.json`)
//! is imported when the private file is absent, preserving ids/used_at and
//! keeping a private backup.
//!
//! [`FileApprovalStore`] is the legacy shared fallback for standalone mode
//! (no daemon, no mandatory system policy): `<state-dir>/shared/approvals.json`
//! with mode `0660` and an exclusive `flock` on `shared/approvals.lock`.

use async_trait::async_trait;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::domain::actor::Actor;
use crate::domain::errors::NodError;
use crate::domain::ports::approval_store::{
    validate_approval, validate_request_approval, Approval, ApprovalAdminPort, ApprovalCheck,
    ApprovalError, ApprovalRequest, ApprovalRequestStatus, ApprovalSnapshot, ApprovalStorePort,
    MAX_PENDING_REQUESTS, MAX_PENDING_REQUESTS_PER_ACTOR,
};
use crate::domain::time::Timestamp;
use crate::infrastructure::state::shared::{
    ensure_private_dir, ensure_shared_dir, ensure_state_layout, open_shared_lock, private_dir,
    shared_dir, write_atomic_private, write_atomic_shared,
};

/// On-disk legacy approvals document version.
pub const APPROVALS_FORMAT_VERSION: u32 = 1;
/// On-disk daemon-private approvals document version.
pub const PRIVATE_APPROVALS_FORMAT_VERSION: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalFile {
    version: u32,
    approvals: Vec<Approval>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateApprovalFile {
    version: u32,
    #[serde(default)]
    approvals: Vec<Approval>,
    #[serde(default)]
    requests: Vec<ApprovalRequest>,
}

/// Stores approvals in the legacy shared state directory (standalone mode).
#[derive(Debug, Clone)]
pub struct FileApprovalStore {
    base: Option<PathBuf>,
    path: PathBuf,
    lock_path: PathBuf,
    legacy_path: Option<PathBuf>,
}

impl FileApprovalStore {
    /// Builds a store rooted at `state_dir` (`shared/approvals.json`).
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let state_dir = state_dir.as_ref();
        let shared = shared_dir(state_dir);
        Self {
            base: Some(state_dir.to_path_buf()),
            path: shared.join("approvals.json"),
            lock_path: shared.join("approvals.lock"),
            legacy_path: Some(state_dir.join("approvals.json")),
        }
    }

    /// Builds a store at an explicit `approvals.json` path.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let lock_path = path.with_extension("lock");
        Self {
            base: None,
            path,
            lock_path,
            legacy_path: None,
        }
    }

    /// The approvals document path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn ensure_parent(&self) -> Result<(), NodError> {
        if let Some(base) = &self.base {
            ensure_state_layout(base).map_err(|error| {
                NodError::config(format!(
                    "cannot create state layout {}: {error}",
                    base.display()
                ))
            })?;
        }
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        ensure_shared_dir(parent).map_err(|error| {
            NodError::config(format!(
                "cannot create approval state dir {}: {error}",
                parent.display()
            ))
        })
    }

    fn lock(&self) -> Result<File, NodError> {
        self.ensure_parent()?;
        let file = open_shared_lock(&self.lock_path).map_err(|error| {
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

    fn parse_file(path: &Path) -> Result<Vec<Approval>, NodError> {
        let raw = fs::read_to_string(path).map_err(|error| {
            NodError::config(format!("cannot read approvals {}: {error}", path.display()))
        })?;
        let parsed: ApprovalFile = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!("corrupt approvals {}: {error}", path.display()))
        })?;
        if parsed.version != APPROVALS_FORMAT_VERSION {
            return Err(NodError::config(format!(
                "unsupported approvals version {} in {} (expected {})",
                parsed.version,
                path.display(),
                APPROVALS_FORMAT_VERSION
            )));
        }
        Ok(parsed.approvals)
    }

    fn read_unlocked(&self) -> Result<Vec<Approval>, NodError> {
        if self.path.exists() {
            return Self::parse_file(&self.path);
        }
        if let Some(legacy) = &self.legacy_path {
            if legacy.exists() {
                return Self::parse_file(legacy);
            }
        }
        Ok(Vec::new())
    }

    fn write_unlocked(&self, approvals: Vec<Approval>) -> Result<(), NodError> {
        self.ensure_parent()?;
        let document = ApprovalFile {
            version: APPROVALS_FORMAT_VERSION,
            approvals,
        };
        let raw = serde_json::to_vec_pretty(&document)
            .map_err(|error| NodError::config(format!("cannot serialize approvals: {error}")))?;
        write_atomic_shared(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write approvals {}: {error}",
                self.path.display()
            ))
        })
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

/// Daemon-private approval store with pending requests (H3).
#[derive(Debug)]
pub struct PrivateApprovalStore {
    base: PathBuf,
    path: PathBuf,
    lock: Mutex<()>,
}

impl PrivateApprovalStore {
    /// Builds a store rooted at `<state_dir>/private/approvals.json`.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let base = state_dir.as_ref().to_path_buf();
        let path = private_dir(&base).join("approvals.json");
        Self {
            base,
            path,
            lock: Mutex::new(()),
        }
    }

    /// Builds a store at an explicit private path.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let base = path
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            base,
            path,
            lock: Mutex::new(()),
        }
    }

    /// The private approvals document path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn with_lock<T>(&self, operation: impl FnOnce() -> T) -> T {
        let guard = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = &guard;
        operation()
    }

    fn ensure_layout(&self) -> Result<(), NodError> {
        ensure_state_layout(&self.base).map_err(|error| {
            NodError::config(format!(
                "cannot create state layout {}: {error}",
                self.base.display()
            ))
        })?;
        ensure_private_dir(&private_dir(&self.base)).map_err(|error| {
            NodError::config(format!(
                "cannot create private state dir {}: {error}",
                private_dir(&self.base).display()
            ))
        })
    }

    fn read_unlocked(&self) -> Result<PrivateApprovalFile, NodError> {
        if !self.path.exists() {
            return Ok(PrivateApprovalFile {
                version: PRIVATE_APPROVALS_FORMAT_VERSION,
                approvals: Vec::new(),
                requests: Vec::new(),
            });
        }
        let raw = fs::read_to_string(&self.path).map_err(|error| {
            NodError::config(format!(
                "cannot read private approvals {}: {error}",
                self.path.display()
            ))
        })?;
        let parsed: PrivateApprovalFile = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!(
                "corrupt private approvals {}: {error}",
                self.path.display()
            ))
        })?;
        if parsed.version != PRIVATE_APPROVALS_FORMAT_VERSION
            && parsed.version != APPROVALS_FORMAT_VERSION
        {
            return Err(NodError::config(format!(
                "unsupported private approvals version {} in {} (expected {})",
                parsed.version,
                self.path.display(),
                PRIVATE_APPROVALS_FORMAT_VERSION
            )));
        }
        Ok(parsed)
    }

    fn write_unlocked(&self, document: PrivateApprovalFile) -> Result<(), NodError> {
        self.ensure_layout()?;
        let raw = serde_json::to_vec_pretty(&document).map_err(|error| {
            NodError::config(format!("cannot serialize private approvals: {error}"))
        })?;
        write_atomic_private(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write private approvals {}: {error}",
                self.path.display()
            ))
        })
    }

    fn create_sync(&self, approval: Approval) -> Result<(), NodError> {
        self.with_lock(|| {
            let mut document = self.read_unlocked()?;
            if document
                .approvals
                .iter()
                .any(|existing| existing.id == approval.id)
            {
                return Err(NodError::config(format!(
                    "approval '{}' already exists",
                    approval.id
                )));
            }
            document.approvals.push(approval);
            self.write_unlocked(document)
        })
    }

    fn consume_sync(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
        self.with_lock(|| {
            let mut document = self
                .read_unlocked()
                .map_err(|error| ApprovalError::Io(error.to_string()))?;
            let index = document
                .approvals
                .iter()
                .position(|approval| approval.id == check.approval_id)
                .ok_or_else(|| ApprovalError::NotFound(check.approval_id.to_string()))?;
            validate_approval(&document.approvals[index], &check)?;
            document.approvals[index].used_at = Some(check.now);
            let consumed = document.approvals[index].clone();
            self.write_unlocked(document)
                .map_err(|error| ApprovalError::Io(error.to_string()))?;
            Ok(consumed)
        })
    }

    fn list_sync(&self) -> Result<Vec<Approval>, NodError> {
        self.with_lock(|| Ok(self.read_unlocked()?.approvals))
    }

    fn create_request_sync(&self, request: ApprovalRequest) -> Result<(), ApprovalError> {
        self.with_lock(|| {
            let mut document = self
                .read_unlocked()
                .map_err(|error| ApprovalError::Io(error.to_string()))?;
            if document
                .approvals
                .iter()
                .any(|existing| existing.id == request.id)
                || document
                    .requests
                    .iter()
                    .any(|existing| existing.id == request.id)
            {
                return Err(ApprovalError::InvalidInput(format!(
                    "approval request '{}' already exists",
                    request.id
                )));
            }
            let pending: Vec<&ApprovalRequest> = document
                .requests
                .iter()
                .filter(|existing| existing.status == ApprovalRequestStatus::Pending)
                .collect();
            if pending.len() >= MAX_PENDING_REQUESTS {
                return Err(ApprovalError::TooManyPending(format!(
                    "store already has {MAX_PENDING_REQUESTS} pending requests"
                )));
            }
            let per_actor = pending
                .iter()
                .filter(|existing| existing.requester.same_identity(&request.requester))
                .count();
            if per_actor >= MAX_PENDING_REQUESTS_PER_ACTOR {
                return Err(ApprovalError::TooManyPending(format!(
                    "requester already has {MAX_PENDING_REQUESTS_PER_ACTOR} pending requests"
                )));
            }
            document.requests.push(request);
            self.write_unlocked(document)
                .map_err(|error| ApprovalError::Io(error.to_string()))
        })
    }

    fn approve_request_sync(
        &self,
        request_id: uuid::Uuid,
        approver: Actor,
        now: Timestamp,
    ) -> Result<Approval, ApprovalError> {
        self.with_lock(|| {
            let mut document = self
                .read_unlocked()
                .map_err(|error| ApprovalError::Io(error.to_string()))?;
            let index = document
                .requests
                .iter()
                .position(|request| request.id == request_id)
                .ok_or_else(|| ApprovalError::NotFound(request_id.to_string()))?;
            validate_request_approval(&document.requests[index], &approver, now)?;
            if document
                .approvals
                .iter()
                .any(|existing| existing.id == request_id)
            {
                return Err(ApprovalError::Used);
            }
            let request = &document.requests[index];
            let approval = Approval {
                id: request.id,
                capability: request.capability.clone(),
                plan_hash: request.plan_hash.clone(),
                created_by: approver,
                created_at: now,
                expires_at: request.expires_at,
                used_at: None,
            };
            document.requests[index].status = ApprovalRequestStatus::Approved;
            document.approvals.push(approval.clone());
            self.write_unlocked(document)
                .map_err(|error| ApprovalError::Io(error.to_string()))?;
            Ok(approval)
        })
    }

    fn snapshot_sync(&self) -> Result<ApprovalSnapshot, NodError> {
        self.with_lock(|| {
            let document = self.read_unlocked()?;
            Ok(ApprovalSnapshot {
                approvals: document.approvals,
                requests: document.requests,
            })
        })
    }

    /// Imports legacy approvals when the private file is absent.
    ///
    /// Legacy sources are `<state-dir>/approvals.json` (phase D) and
    /// `<state-dir>/shared/approvals.json` (standalone fallback). Entries keep
    /// their ids and `used_at`; the standalone source wins on duplicate ids.
    /// Each source is backed up under `private/` before the legacy files are
    /// removed.
    pub fn migrate_legacy(&self) -> Result<bool, NodError> {
        self.with_lock(|| {
            if self.path.exists() {
                return Ok(false);
            }
            let sources = [
                (
                    shared_dir(&self.base).join("approvals.json"),
                    shared_dir(&self.base).join("approvals.lock"),
                    private_dir(&self.base).join("approvals.legacy-shared.json.bak"),
                ),
                (
                    self.base.join("approvals.json"),
                    self.base.join("approvals.lock"),
                    private_dir(&self.base).join("approvals.legacy.json.bak"),
                ),
            ];
            let mut collected: Vec<Approval> = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            let mut migrated_sources: Vec<(PathBuf, PathBuf, PathBuf, Vec<u8>)> = Vec::new();
            for (source, lock, backup) in sources {
                if !source.exists() {
                    continue;
                }
                let raw = fs::read(&source).map_err(|error| {
                    NodError::config(format!(
                        "cannot read legacy approvals {}: {error}",
                        source.display()
                    ))
                })?;
                let parsed: ApprovalFile = serde_json::from_slice(&raw).map_err(|error| {
                    NodError::config(format!(
                        "corrupt legacy approvals {}: {error}",
                        source.display()
                    ))
                })?;
                if parsed.version != APPROVALS_FORMAT_VERSION {
                    return Err(NodError::config(format!(
                        "unsupported legacy approvals version {} in {}",
                        parsed.version,
                        source.display()
                    )));
                }
                for approval in parsed.approvals {
                    if seen.insert(approval.id) {
                        collected.push(approval);
                    }
                }
                migrated_sources.push((source, lock, backup, raw));
            }
            if migrated_sources.is_empty() {
                return Ok(false);
            }
            self.ensure_layout()?;
            for (_, _, backup, raw) in &migrated_sources {
                write_atomic_private(backup, raw).map_err(|error| {
                    NodError::config(format!(
                        "cannot write approval migration backup {}: {error}",
                        backup.display()
                    ))
                })?;
            }
            self.write_unlocked(PrivateApprovalFile {
                version: PRIVATE_APPROVALS_FORMAT_VERSION,
                approvals: collected,
                requests: Vec::new(),
            })?;
            for (source, lock, _, _) in &migrated_sources {
                let _ = fs::remove_file(source);
                let _ = fs::remove_file(lock);
            }
            Ok(true)
        })
    }
}

#[async_trait]
impl ApprovalStorePort for PrivateApprovalStore {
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

#[async_trait]
impl ApprovalAdminPort for PrivateApprovalStore {
    async fn create_request(&self, request: ApprovalRequest) -> Result<(), ApprovalError> {
        self.create_request_sync(request)
    }

    async fn approve_request(
        &self,
        request_id: uuid::Uuid,
        approver: Actor,
        now: Timestamp,
    ) -> Result<Approval, ApprovalError> {
        self.approve_request_sync(request_id, approver, now)
    }

    async fn get_request(
        &self,
        request_id: uuid::Uuid,
    ) -> Result<Option<ApprovalRequest>, NodError> {
        self.with_lock(|| {
            Ok(self
                .read_unlocked()?
                .requests
                .into_iter()
                .find(|request| request.id == request_id))
        })
    }

    async fn list_requests(&self) -> Result<Vec<ApprovalRequest>, NodError> {
        self.with_lock(|| Ok(self.read_unlocked()?.requests))
    }

    async fn snapshot(&self) -> Result<ApprovalSnapshot, NodError> {
        self.snapshot_sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::time::from_unix_secs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::tempdir;
    use uuid::Uuid;

    fn actor(uid: u32, user: &str) -> Actor {
        Actor {
            uid,
            user: user.to_string(),
            groups: Vec::new(),

            agent: None,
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

    fn request(capability: &str, plan_hash: Option<&str>) -> ApprovalRequest {
        ApprovalRequest {
            id: Uuid::new_v4(),
            capability: capability.to_string(),
            plan_hash: plan_hash.map(str::to_string),
            requester: actor(1001, "bob"),
            reason: "need to deploy".to_string(),
            created_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_900),
            status: ApprovalRequestStatus::Pending,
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
        let dir_meta = fs::metadata(dir.path()).unwrap();
        let dir_mode = dir_meta.permissions().mode() & 0o7777;
        assert_eq!(dir_mode, 0o750);
        let shared_meta = fs::metadata(dir.path().join("shared")).unwrap();
        assert_eq!(shared_meta.permissions().mode() & 0o777, 0o770);
        let file_meta = fs::metadata(store.path()).unwrap();
        let mode = file_meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
        assert_eq!(file_meta.gid(), dir_meta.gid());
        let lock_path = dir.path().join("shared/approvals.lock");
        let lock_meta = fs::metadata(&lock_path).unwrap();
        let lock_mode = lock_meta.permissions().mode() & 0o777;
        assert_eq!(lock_mode, 0o660);
        assert_eq!(lock_meta.gid(), dir_meta.gid());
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

    #[test]
    fn concurrent_consume_only_succeeds_once() {
        let dir = tempdir().unwrap();
        let store = std::sync::Arc::new(FileApprovalStore::new(dir.path()));
        let approval = approval("deploy_apply", Some("sha256:abc"));
        store.create_sync(approval.clone()).unwrap();

        let mut handles = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let approval = approval.clone();
            handles.push(std::thread::spawn(move || {
                store.consume_sync(check(&approval))
            }));
        }
        let mut successes = 0;
        let mut used = 0;
        for handle in handles {
            match handle.join().unwrap() {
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
        fs::create_dir_all(dir.path().join("shared")).unwrap();
        fs::write(store.path(), r#"{"version":9,"approvals":[]}"#).unwrap();
        let error = store.list().await.unwrap_err();
        assert!(matches!(error, NodError::Config { .. }));
    }

    #[tokio::test]
    async fn private_store_creates_request_and_approves_it_atomically() {
        let dir = tempdir().unwrap();
        let store = PrivateApprovalStore::new(dir.path());
        let request = request("deploy_apply", Some("sha256:abc"));
        store.create_request(request.clone()).await.unwrap();
        let snapshot = store.snapshot().await.unwrap();
        assert_eq!(snapshot.requests, vec![request.clone()]);
        assert!(snapshot.approvals.is_empty());

        let approval = store
            .approve_request(
                request.id,
                actor(1000, "alice"),
                from_unix_secs(1_700_000_100),
            )
            .await
            .unwrap();
        assert_eq!(approval.id, request.id);
        assert_eq!(approval.capability, request.capability);
        assert_eq!(approval.plan_hash, request.plan_hash);
        assert_eq!(approval.created_by, actor(1000, "alice"));
        assert_eq!(approval.expires_at, request.expires_at);
        assert_eq!(
            store
                .approve_request(
                    request.id,
                    actor(1000, "alice"),
                    from_unix_secs(1_700_000_101)
                )
                .await
                .unwrap_err(),
            ApprovalError::Used
        );
        let snapshot = store.snapshot().await.unwrap();
        assert_eq!(snapshot.requests[0].status, ApprovalRequestStatus::Approved);
        assert_eq!(snapshot.approvals.len(), 1);

        let consumed = store.consume(check(&approval)).await.unwrap();
        assert_eq!(consumed.used_at, Some(from_unix_secs(1_700_000_100)));
        assert_eq!(
            store.consume(check(&approval)).await.unwrap_err(),
            ApprovalError::Used
        );
    }

    #[tokio::test]
    async fn private_store_rejects_expired_and_self_request_approval() {
        let dir = tempdir().unwrap();
        let store = PrivateApprovalStore::new(dir.path());
        let mut expired = request("deploy_apply", Some("sha256:abc"));
        expired.expires_at = from_unix_secs(1_700_000_050);
        store.create_request(expired.clone()).await.unwrap();
        assert_eq!(
            store
                .approve_request(
                    expired.id,
                    actor(1000, "alice"),
                    from_unix_secs(1_700_000_100)
                )
                .await
                .unwrap_err(),
            ApprovalError::Expired
        );

        let own = request("deploy_apply", Some("sha256:def"));
        let own_id = own.id;
        let requester = own.requester.clone();
        store.create_request(own).await.unwrap();
        assert!(matches!(
            store
                .approve_request(own_id, requester, from_unix_secs(1_700_000_100))
                .await
                .unwrap_err(),
            ApprovalError::SelfApproval(_)
        ));
    }

    #[tokio::test]
    async fn private_store_limits_pending_requests_per_actor() {
        let dir = tempdir().unwrap();
        let store = PrivateApprovalStore::new(dir.path());
        for index in 0..MAX_PENDING_REQUESTS_PER_ACTOR {
            let mut item = request("deploy_apply", Some("sha256:abc"));
            item.reason = format!("request {index}");
            store.create_request(item).await.unwrap();
        }
        let error = store
            .create_request(request("deploy_apply", Some("sha256:abc")))
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "pending_limit");
    }

    #[test]
    fn private_store_concurrent_consume_only_succeeds_once() {
        let dir = tempdir().unwrap();
        let store = std::sync::Arc::new(PrivateApprovalStore::new(dir.path()));
        let approval = approval("deploy_apply", Some("sha256:abc"));
        store.create_sync(approval.clone()).unwrap();

        let mut handles = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let approval = approval.clone();
            handles.push(std::thread::spawn(move || {
                store.consume_sync(check(&approval))
            }));
        }
        let mut successes = 0;
        let mut used = 0;
        for handle in handles {
            match handle.join().unwrap() {
                Ok(_) => successes += 1,
                Err(ApprovalError::Used) => used += 1,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert_eq!(successes, 1);
        assert_eq!(used, 7);
    }

    #[tokio::test]
    async fn private_store_migrates_legacy_approvals_with_backup() {
        let dir = tempdir().unwrap();
        let legacy = approval("deploy_apply", Some("sha256:abc"));
        let mut used = approval("rollback_apply", None);
        used.used_at = Some(from_unix_secs(1_700_000_050));
        let document = ApprovalFile {
            version: 1,
            approvals: vec![legacy.clone(), used.clone()],
        };
        fs::write(
            dir.path().join("approvals.json"),
            serde_json::to_vec_pretty(&document).unwrap(),
        )
        .unwrap();

        let store = PrivateApprovalStore::new(dir.path());
        assert!(store.migrate_legacy().unwrap());
        let listed = store.list().await.unwrap();
        assert_eq!(listed, vec![legacy.clone(), used.clone()]);
        assert_eq!(
            listed
                .iter()
                .find(|item| item.id == used.id)
                .unwrap()
                .used_at,
            used.used_at
        );
        assert!(!dir.path().join("approvals.json").exists());
        let backup = dir.path().join("private/approvals.legacy.json.bak");
        assert!(backup.exists());
        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let private_meta = fs::metadata(store.path()).unwrap();
        assert_eq!(private_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(dir.path().join("private"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        // Private state is never group-writable.
        assert_eq!(private_meta.permissions().mode() & 0o077, 0);
        // Idempotent when the private file already exists.
        assert!(!store.migrate_legacy().unwrap());
    }
}
