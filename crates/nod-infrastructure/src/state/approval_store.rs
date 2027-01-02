//! Daemon-private approval store (P1 + H3).
//!
//! The store lives at `<state-dir>/private/approvals.json` (version 3, mode
//! `0600`, daemon single writer, atomic replace) and holds both approvals and
//! pending approval requests. There is no shared-file fallback or legacy
//! migration: approvals are daemon-mediated.

use async_trait::async_trait;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::state::shared::{
    ensure_private_dir, ensure_state_layout, private_dir, write_atomic_private,
};
use nod_domain::actor::Actor;
use nod_domain::errors::NodError;
use nod_domain::ports::approval_store::{
    validate_approval, validate_request_approval, Approval, ApprovalAdminPort,
    ApprovalAssertionPort, ApprovalCheck, ApprovalError, ApprovalRequest, ApprovalRequestStatus,
    ApprovalSnapshot, ApprovalStorePort, AssertionConsumption, MAX_PENDING_REQUESTS,
    MAX_PENDING_REQUESTS_PER_ACTOR,
};
use nod_domain::time::Timestamp;

/// On-disk daemon-private approvals document version.
pub const PRIVATE_APPROVALS_FORMAT_VERSION: u32 = 3;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateApprovalFile {
    version: u32,
    #[serde(default)]
    approvals: Vec<Approval>,
    #[serde(default)]
    requests: Vec<ApprovalRequest>,
    #[serde(default)]
    consumed_assertions: Vec<AssertionConsumption>,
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
                consumed_assertions: Vec::new(),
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
        if parsed.version != PRIVATE_APPROVALS_FORMAT_VERSION {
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

    fn consume_assertion_sync(
        &self,
        consumption: AssertionConsumption,
    ) -> Result<(), ApprovalError> {
        if consumption.approval_id.trim().is_empty() || consumption.approval_id.len() > 256 {
            return Err(ApprovalError::InvalidInput(
                "approval assertion id must be 1..=256 characters".to_string(),
            ));
        }
        self.with_lock(|| {
            let mut document = self
                .read_unlocked()
                .map_err(|error| ApprovalError::Io(error.to_string()))?;
            document
                .consumed_assertions
                .retain(|entry| entry.expires_at > consumption.consumed_at);
            if document
                .consumed_assertions
                .iter()
                .any(|entry| entry.approval_id == consumption.approval_id)
            {
                return Err(ApprovalError::Used);
            }
            if document.consumed_assertions.len() >= 4096 {
                return Err(ApprovalError::TooManyPending(
                    "approval assertion replay cache is full".to_string(),
                ));
            }
            document.consumed_assertions.push(consumption);
            self.write_unlocked(document)
                .map_err(|error| ApprovalError::Io(error.to_string()))?;
            Ok(())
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

#[async_trait]
impl ApprovalAssertionPort for PrivateApprovalStore {
    async fn consume_assertion(
        &self,
        consumption: AssertionConsumption,
    ) -> Result<(), ApprovalError> {
        self.consume_assertion_sync(consumption)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::time::from_unix_secs;
    use std::os::unix::fs::PermissionsExt;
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
        let store = PrivateApprovalStore::new(dir.path());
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
        assert_eq!(value["version"], PRIVATE_APPROVALS_FORMAT_VERSION);
        let dir_meta = fs::metadata(dir.path()).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o7777, 0o750);
        let file_meta = fs::metadata(store.path()).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(dir.path().join("private"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
    }

    #[tokio::test]
    async fn expiry_wrong_plan_and_self_approval_do_not_consume() {
        let dir = tempdir().unwrap();
        let store = PrivateApprovalStore::new(dir.path());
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
    async fn config_commit_approval_round_trips_with_unchanged_v3_format() {
        let dir = tempdir().unwrap();
        let store = PrivateApprovalStore::new(dir.path());
        let digest = "a".repeat(64);
        let approval = approval("config_commit", Some(&digest));
        store.create(approval.clone()).await.unwrap();
        let raw = fs::read_to_string(store.path()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["version"], PRIVATE_APPROVALS_FORMAT_VERSION);
        assert_eq!(value["approvals"][0]["capability"], "config_commit");
        assert_eq!(value["approvals"][0]["plan_hash"], digest);
        assert_eq!(
            store.consume(check(&approval)).await.unwrap().capability,
            "config_commit"
        );
        assert_eq!(
            store.consume(check(&approval)).await.unwrap_err(),
            ApprovalError::Used
        );
    }

    #[tokio::test]
    async fn corrupt_or_unsupported_file_is_a_config_error() {
        let dir = tempdir().unwrap();
        let store = PrivateApprovalStore::new(dir.path());
        fs::create_dir_all(dir.path().join("private")).unwrap();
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
}
