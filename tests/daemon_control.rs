//! Integration tests for the local UDS JSON-RPC control server/client, peer
//! policy and startup order (ADR-048).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Notify;

use nod::application::agent::AgentService;
use nod::application::approval::ApprovalService;
use nod::application::audit::AuditService;
use nod::application::context::AppContext;
use nod::application::use_cases::sync_cycle;
use nod::domain::control::{Activity, Lifecycle, ResolvedDaemonTarget};
use nod::domain::errors::NodError;
use nod::domain::event::EventCursor;
use nod::domain::governance::{PolicyDocument, PolicySet};
use nod::domain::health::DeploymentReport;
use nod::domain::host::{BuilderHost, HostEntity};
use nod::domain::node_config::{GitOpsConfig, NodeConfig};
use nod::domain::ports::approval_store::{
    ApprovalAdminPort, ApprovalRequestStatus, ApprovalStorePort,
};
use nod::domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};
use nod::domain::ports::deployer::DeployerPort;
use nod::domain::ports::evaluator::EvaluatorPort;
use nod::domain::ports::git::GitPort;
use nod::domain::ports::sync_lock::{LockGuard, RuntimeLockPort, SyncLockPort};
use nod::domain::ports::sync_state::SyncStatePort;
use nod::domain::sync::SyncState;
use nod::domain::watch::SyncOptions;
use nod::infrastructure::control::protocol::{read_frame, write_frame, RequestId, MAX_FRAME_BYTES};
use nod::infrastructure::control::DaemonClient;
use nod::infrastructure::state::{
    FileAgentCredentialStore, JsonlEventLog, PrivateApprovalStore, PrivateAuditStore,
    TokioEventBroadcast,
};
use nod::node::daemon::{
    DaemonConfig, DaemonRuntime, FollowCloseReason, FollowItem, RuntimeHandle,
};
use nod::node::local_api::DaemonServer;

struct TestEvaluator {
    hosts: Vec<HostEntity>,
    block_discover: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl TestEvaluator {
    fn new(hosts: Vec<HostEntity>) -> Self {
        Self {
            hosts,
            block_discover: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
        }
    }
}

#[async_trait]
impl EvaluatorPort for TestEvaluator {
    async fn discover_hosts(
        &self,
        _flake_path: &Path,
        _verbose: bool,
    ) -> Result<Vec<HostEntity>, NodError> {
        if self.block_discover.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(self.hosts.clone())
    }

    async fn build_toplevel<'a>(
        &self,
        _flake_path: &Path,
        _host_name: &str,
        _closure_attr: Option<String>,
        _builder: Option<&'a BuilderHost>,
        _verbose: bool,
    ) -> Result<PathBuf, NodError> {
        Ok(PathBuf::from("/nix/store/test"))
    }
}

struct NoDeployer;

#[async_trait]
impl DeployerPort for NoDeployer {
    async fn check_reachability(&self, _host: &HostEntity) -> Result<bool, NodError> {
        Ok(true)
    }
    async fn current_closure(&self, _host: &HostEntity) -> Result<Option<PathBuf>, NodError> {
        Ok(None)
    }
    async fn deploy_and_activate(
        &self,
        _host: &HostEntity,
        _closure: &Path,
        _action: &str,
        _verbose: bool,
    ) -> Result<DeploymentReport, NodError> {
        Err(NodError::internal("not used"))
    }
    async fn rollback(&self, _host: &HostEntity) -> Result<(), NodError> {
        Ok(())
    }
}

struct TestGit {
    block_dirty: AtomicBool,
    dirty_entered: Notify,
    dirty_release: Notify,
}

impl TestGit {
    fn new() -> Self {
        Self {
            block_dirty: AtomicBool::new(false),
            dirty_entered: Notify::new(),
            dirty_release: Notify::new(),
        }
    }

    fn blocking() -> Self {
        Self {
            block_dirty: AtomicBool::new(true),
            dirty_entered: Notify::new(),
            dirty_release: Notify::new(),
        }
    }
}

#[async_trait]
impl GitPort for TestGit {
    async fn is_dirty(&self, _repo: &Path) -> Result<bool, NodError> {
        if self.block_dirty.swap(false, Ordering::SeqCst) {
            self.dirty_entered.notify_one();
            self.dirty_release.notified().await;
        }
        Ok(false)
    }
    async fn local_head(&self, _repo: &Path) -> Result<String, NodError> {
        Ok("aaa".to_string())
    }
    async fn remote_head(
        &self,
        _repo: &Path,
        _remote: &str,
        _branch: &str,
    ) -> Result<String, NodError> {
        Ok("aaa".to_string())
    }
    async fn fetch(&self, _repo: &Path, _remote: &str, _branch: &str) -> Result<(), NodError> {
        Ok(())
    }
    async fn fast_forward(
        &self,
        _repo: &Path,
        _remote: &str,
        _branch: &str,
    ) -> Result<String, NodError> {
        Ok("aaa".to_string())
    }
    async fn is_ancestor(
        &self,
        _repo: &Path,
        _ancestor: &str,
        _descendant: &str,
    ) -> Result<bool, NodError> {
        Ok(true)
    }
    async fn verify_signature(&self, _repo: &Path, _rev: &str) -> Result<bool, NodError> {
        Ok(true)
    }
}

struct TestSyncState;

#[async_trait]
impl SyncStatePort for TestSyncState {
    async fn load(&self) -> Result<Option<SyncState>, NodError> {
        Ok(None)
    }
    async fn save(&self, _state: &SyncState) -> Result<(), NodError> {
        Ok(())
    }
}

struct TestLock {
    acquires: AtomicUsize,
}

impl TestLock {
    fn new() -> Self {
        Self {
            acquires: AtomicUsize::new(0),
        }
    }
}

impl SyncLockPort for TestLock {
    fn is_held(&self, _state_dir: &Path) -> bool {
        false
    }
    fn acquire(&self, _state_dir: &Path) -> Result<LockGuard, NodError> {
        self.acquires.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(()))
    }
}

impl RuntimeLockPort for TestLock {
    fn is_held(&self, _state_dir: &Path) -> bool {
        false
    }
    fn acquire(&self, _state_dir: &Path) -> Result<LockGuard, NodError> {
        Ok(Box::new(()))
    }
}

fn gitops_host(name: &str, is_self: bool, targets: &[&str]) -> HostEntity {
    let mut host = HostEntity::new(name, "127.0.0.1", is_self);
    host.nod_config.daemon.enable = true;
    host.nod_config.node = Some(NodeConfig {
        gitops: Some(GitOpsConfig {
            targets: targets.iter().map(|value| value.to_string()).collect(),
            ..Default::default()
        }),
        ..Default::default()
    });
    host
}

fn default_evaluator() -> Arc<TestEvaluator> {
    Arc::new(TestEvaluator::new(vec![gitops_host(
        "self",
        true,
        &["self"],
    )]))
}

fn test_options(dir: &Path) -> SyncOptions {
    SyncOptions {
        interval_secs: 60,
        gate_interval_secs: 0,
        jitter_percent: 0,
        concurrency: 1,
        strategy: nod_domain::plan::RolloutStrategy::All,
        targets: vec!["self".to_string()],
        state_dir: dir.to_path_buf(),
        ..Default::default()
    }
}

fn build_runtime(
    dir: &Path,
    evaluator: Arc<TestEvaluator>,
    broadcast_capacity: usize,
) -> (DaemonRuntime, RuntimeHandle, LockGuard, Arc<TestLock>) {
    build_runtime_with_git(dir, evaluator, Arc::new(TestGit::new()), broadcast_capacity)
}

fn build_runtime_with_git(
    dir: &Path,
    evaluator: Arc<TestEvaluator>,
    git: Arc<dyn GitPort>,
    broadcast_capacity: usize,
) -> (DaemonRuntime, RuntimeHandle, LockGuard, Arc<TestLock>) {
    build_runtime_full(dir, evaluator, git, broadcast_capacity, None)
}

fn build_runtime_full(
    dir: &Path,
    evaluator: Arc<TestEvaluator>,
    git: Arc<dyn GitPort>,
    broadcast_capacity: usize,
    policy: Option<Arc<PolicySet>>,
) -> (DaemonRuntime, RuntimeHandle, LockGuard, Arc<TestLock>) {
    build_runtime_with_node_config(dir, evaluator, git, broadcast_capacity, policy, None)
}

fn build_runtime_with_node_config(
    dir: &Path,
    evaluator: Arc<TestEvaluator>,
    git: Arc<dyn GitPort>,
    broadcast_capacity: usize,
    policy: Option<Arc<PolicySet>>,
    node_config: Option<NodeConfig>,
) -> (DaemonRuntime, RuntimeHandle, LockGuard, Arc<TestLock>) {
    let lock_port = Arc::new(TestLock::new());
    let audit_store = Arc::new(PrivateAuditStore::open(dir).unwrap());
    let audit_service = Arc::new(AuditService::new(audit_store.clone()));
    let ctx = AppContext::new(evaluator, Arc::new(NoDeployer), Arc::new(NoDeployer))
        .with_git_port(git)
        .with_sync_state(Arc::new(TestSyncState))
        .with_sync_lock(lock_port.clone())
        .with_runtime_lock(lock_port.clone())
        .with_audit_store(audit_store);
    let lock = ctx.sync_lock().unwrap().acquire(dir).unwrap();
    let options = test_options(dir);
    sync_cycle::validate_options(&options).unwrap();
    let agent_store = Arc::new(FileAgentCredentialStore::new(dir));
    let approval_store = Arc::new(PrivateApprovalStore::new(dir));
    let mut config = DaemonConfig::new("/flake", options)
        .with_agent_service(Arc::new(AgentService::new(agent_store)))
        .with_approval_service(Arc::new(ApprovalService::new(approval_store)))
        .with_audit_service(audit_service);
    if let Some(policy) = policy {
        config = config.with_policy(Some(policy));
    }
    if let Some(node_config) = node_config {
        config = config.with_node_config(node_config);
    }
    let runtime = DaemonRuntime::new(
        ctx,
        config,
        Arc::new(JsonlEventLog::new(dir)),
        Arc::new(TokioEventBroadcast::new(broadcast_capacity)),
    );
    let handle = runtime.handle();
    (runtime, handle, lock, lock_port)
}

struct RunningDaemon {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    server: Option<DaemonServer>,
    task: tokio::task::JoinHandle<Result<(), NodError>>,
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        // Tests that panic before calling `stop` must not leave the runtime
        // task running in the test's Tokio runtime.
        self.task.abort();
    }
}

impl RunningDaemon {
    async fn start() -> Self {
        Self::start_with_node_config(None).await
    }

    async fn start_runtime_only() -> Self {
        Self::start_inner(None, true).await
    }

    async fn start_with_node_config(node_config: Option<NodeConfig>) -> Self {
        Self::start_inner(node_config, false).await
    }

    async fn start_inner(node_config: Option<NodeConfig>, runtime_only: bool) -> Self {
        let dir = tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let lock_port = Arc::new(TestLock::new());
        let audit_store = Arc::new(PrivateAuditStore::open(dir.path()).unwrap());
        let audit_service = Arc::new(AuditService::new(audit_store.clone()));
        let ctx = AppContext::new(
            default_evaluator(),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_git_port(Arc::new(TestGit::new()))
        .with_sync_state(Arc::new(TestSyncState))
        .with_sync_lock(lock_port.clone())
        .with_runtime_lock(lock_port)
        .with_audit_store(audit_store);
        let lock = ctx.sync_lock().unwrap().acquire(dir.path()).unwrap();
        let mut options = test_options(dir.path());
        if runtime_only {
            options.clear_scope();
        }
        sync_cycle::validate_options(&options).unwrap();
        let mut config = DaemonConfig::new("/flake", options)
            .with_agent_service(Arc::new(AgentService::new(Arc::new(
                FileAgentCredentialStore::new(dir.path()),
            ))))
            .with_approval_service(Arc::new(ApprovalService::new(Arc::new(
                PrivateApprovalStore::new(dir.path()),
            ))))
            .with_audit_service(audit_service);
        if let Some(node_config) = node_config {
            config = config.with_node_config(node_config);
        }
        let runtime = DaemonRuntime::new(
            ctx,
            config,
            Arc::new(JsonlEventLog::new(dir.path())),
            Arc::new(TokioEventBroadcast::new(64)),
        );
        let handle = runtime.handle();
        let server = DaemonServer::bind(&socket, handle.clone()).await.unwrap();
        let task = tokio::spawn(async move { runtime.run_prepared(&lock, Some(&lock)).await });
        let daemon = Self {
            _dir: dir,
            socket,
            server: Some(server),
            task,
        };
        daemon.wait_running().await;
        daemon
    }

    fn target(&self) -> ResolvedDaemonTarget {
        ResolvedDaemonTarget::Local {
            socket: self.socket.display().to_string(),
        }
    }

    fn state_dir(&self) -> &Path {
        self._dir.path()
    }

    async fn wait_running(&self) {
        let client = DaemonClient::new();
        let target = self.target();
        for _ in 0..500 {
            if let Ok(snapshot) = client.status(&target).await {
                if snapshot.lifecycle == Lifecycle::Running && snapshot.activity == Activity::Idle {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("daemon did not become running and idle");
    }

    async fn stop(mut self) {
        let client = DaemonClient::new();
        let _ = client.drain(&self.target()).await;
        match tokio::time::timeout(Duration::from_secs(5), &mut self.task).await {
            Ok(result) => {
                result
                    .expect("daemon task panicked")
                    .expect("daemon failed");
            }
            Err(_) => {
                self.task.abort();
                panic!("daemon did not stop after drain");
            }
        }
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
    }
}

struct RawClient {
    reader: BufReader<tokio::io::ReadHalf<UnixStream>>,
    writer: tokio::io::WriteHalf<UnixStream>,
    next_id: i64,
}

impl RawClient {
    async fn connect(path: &Path) -> Self {
        let stream = UnixStream::connect(path).await.unwrap();
        let (read_half, write_half) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            next_id: 1,
        }
    }

    async fn send_line(&mut self, line: &str) {
        write_frame(&mut self.writer, line).await.unwrap();
    }

    async fn read_value(&mut self) -> Value {
        match tokio::time::timeout(
            Duration::from_secs(5),
            read_frame(&mut self.reader, MAX_FRAME_BYTES),
        )
        .await
        .expect("timed out waiting for control frame")
        .unwrap()
        {
            nod::infrastructure::control::protocol::Frame::Line(bytes) => {
                serde_json::from_slice(&bytes).unwrap()
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.next_id;
        self.next_id += 1;
        let line = nod::infrastructure::control::protocol::encode_request(
            &RequestId::Number(id),
            method,
            &params,
        )
        .unwrap();
        self.send_line(&line).await;
        let mut notifications = Vec::new();
        loop {
            let value = self.read_value().await;
            if value.get("id") == Some(&json!(id)) {
                return (value, notifications);
            }
            notifications.push(value);
        }
    }

    async fn initialize(&mut self) -> Value {
        let (response, _) = self
            .request(
                "initialize",
                json!({
                    "protocol_version": 1,
                    "client": { "name": "test", "version": "0.1" }
                }),
            )
            .await;
        response
    }
}

#[tokio::test]
async fn local_uds_capability_execute_runs_the_bound_local_provider() {
    let node_config = NodeConfig::parse("[capabilities]\nenabled = [\"exec.status\"]\n").unwrap();
    let daemon = RunningDaemon::start_with_node_config(Some(node_config)).await;
    let mut client = RawClient::connect(&daemon.socket).await;
    let initialized = client.initialize().await;
    assert_eq!(initialized["result"]["protocol_version"], 1);

    let (response, _) = client
        .request(
            "capability.execute",
            json!({
                "capability": "exec.status",
                "arguments": {"kind": "status"}
            }),
        )
        .await;
    assert!(
        response.get("error").is_none(),
        "capability.execute failed: {response}"
    );
    assert!(
        response["result"]["result"]["host"].is_string(),
        "unexpected capability result: {response}"
    );

    daemon.stop().await;
}

#[tokio::test]
async fn agent_credentials_resolve_and_revoke_over_control_socket() {
    let daemon = RunningDaemon::start().await;
    let client = DaemonClient::new();
    let target = daemon.target();

    let base = client.auth_resolve(&target).await.unwrap();
    assert_eq!(base.agent, None);
    let owner = base.user.clone();

    let issued = client.agent_add(&target, "ci", Some(&owner)).await.unwrap();
    assert_eq!(issued.credential.agent, "ci");
    let token = issued.token.clone();

    let token_client = DaemonClient::new().with_agent_token(Some(token.clone()));
    let actor = token_client.auth_resolve(&target).await.unwrap();
    assert_eq!(actor.agent.as_deref(), Some("ci"));
    assert_eq!(actor.user, owner);
    let agent_request = token_client
        .approval_request(
            &target,
            "deploy_apply",
            Some("sha256:abc"),
            "agent needs approval",
            None,
        )
        .await
        .unwrap();
    assert_eq!(agent_request.requester.agent.as_deref(), Some("ci"));
    assert_eq!(agent_request.requester.user, owner);

    let listed = client.agent_list(&target).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].agent, "ci");
    let listed_json = serde_json::to_string(&listed).unwrap();
    assert!(!listed_json.contains("token"));
    assert!(!listed_json.contains(&token));

    let bad = DaemonClient::new().with_agent_token(Some("nod_bad".into()));
    assert!(matches!(
        bad.auth_resolve(&target).await.unwrap_err(),
        DaemonControlError::InvalidToken(_)
    ));

    let other = client
        .agent_add(&target, "other", Some("someone-else"))
        .await
        .unwrap();
    let other_client = DaemonClient::new().with_agent_token(Some(other.token));
    assert!(matches!(
        other_client.auth_resolve(&target).await.unwrap_err(),
        DaemonControlError::OwnerMismatch(_)
    ));

    let rotated = client.agent_rotate(&target, "ci").await.unwrap();
    assert_ne!(rotated.token, token);
    assert!(matches!(
        token_client.auth_resolve(&target).await.unwrap_err(),
        DaemonControlError::InvalidToken(_)
    ));
    let rotated_client = DaemonClient::new().with_agent_token(Some(rotated.token));
    assert_eq!(
        rotated_client
            .auth_resolve(&target)
            .await
            .unwrap()
            .agent
            .as_deref(),
        Some("ci")
    );

    client.agent_revoke(&target, "ci").await.unwrap();
    assert!(matches!(
        rotated_client.auth_resolve(&target).await.unwrap_err(),
        DaemonControlError::InvalidToken(_)
    ));

    daemon.stop().await;
}

#[tokio::test]
async fn approval_request_approve_and_list_over_control_socket() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let actor = nod::infrastructure::identity::current_actor();
    let policy = Arc::new(PolicySet::from_document(
        PolicyDocument::from_toml_str(&format!(
            r#"version = 1
default = "deny"
approvers = ["uid:{}", "uid:1001"]

[[rules]]
id = "request"
actors = ["*"]
capabilities = ["approval_request"]
effect = "allow"
"#,
            actor.uid
        ))
        .unwrap(),
    ));
    let (runtime, handle, lock, _) = build_runtime_full(
        dir.path(),
        default_evaluator(),
        Arc::new(TestGit::new()),
        64,
        Some(policy),
    );
    let server = DaemonServer::bind(&socket, handle).await.unwrap();
    let mut task = tokio::spawn(async move { runtime.run_prepared(&lock, Some(&lock)).await });
    let target = ResolvedDaemonTarget::Local {
        socket: socket.display().to_string(),
    };
    let client = DaemonClient::new();
    for _ in 0..500 {
        if let Ok(snapshot) = client.status(&target).await {
            if snapshot.lifecycle == Lifecycle::Running {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let store = PrivateApprovalStore::new(dir.path());
    let requester = nod::domain::actor::Actor {
        uid: 1001,
        user: "other".to_string(),
        groups: Vec::new(),
        agent: None,
    };
    let seeded = nod::domain::ports::approval_store::ApprovalRequest {
        id: uuid::Uuid::new_v4(),
        capability: "deploy_apply".to_string(),
        plan_hash: Some("sha256:abc".to_string()),
        requester: requester.clone(),
        reason: "need to deploy".to_string(),
        created_at: nod::domain::time::now(),
        expires_at: nod::domain::time::now() + chrono::Duration::minutes(10),
        status: ApprovalRequestStatus::Pending,
    };
    store.create_request(seeded.clone()).await.unwrap();

    let snapshot = client.approval_list(&target).await.unwrap();
    assert_eq!(snapshot.requests, vec![seeded.clone()]);
    assert!(snapshot.approvals.is_empty());

    let approval = client
        .approval_create(&target, None, None, None, Some(seeded.id))
        .await
        .unwrap();
    assert_eq!(approval.id, seeded.id);
    assert_eq!(approval.capability, "deploy_apply");
    assert_eq!(approval.plan_hash.as_deref(), Some("sha256:abc"));
    assert_eq!(approval.created_by.user, actor.user);

    let snapshot = client.approval_list(&target).await.unwrap();
    assert_eq!(snapshot.requests[0].status, ApprovalRequestStatus::Approved);
    assert_eq!(snapshot.approvals, vec![approval.clone()]);

    let error = client
        .approval_create(&target, None, None, None, Some(seeded.id))
        .await
        .unwrap_err();
    match error {
        DaemonControlError::ApprovalInvalid { reason, .. } => assert_eq!(reason, "used"),
        other => panic!("expected used approval invalid, got {other:?}"),
    }

    // A request created by the approver themselves cannot be self-approved.
    let own_request = client
        .approval_request(
            &target,
            "deploy_apply",
            Some("sha256:abc"),
            "self request",
            Some(60),
        )
        .await
        .unwrap();
    assert_eq!(own_request.status, ApprovalRequestStatus::Pending);
    assert_eq!(own_request.requester.user, actor.user);
    let error = client
        .approval_create(&target, None, None, None, Some(own_request.id))
        .await
        .unwrap_err();
    match error {
        DaemonControlError::ApprovalInvalid { reason, .. } => assert_eq!(reason, "self_approval"),
        other => panic!("expected self_approval, got {other:?}"),
    }

    // A seeded approval from a distinct approver can be consumed by this peer.
    let approval_to_consume = nod::domain::ports::approval_store::Approval {
        id: uuid::Uuid::new_v4(),
        capability: "deploy_apply".to_string(),
        plan_hash: Some("sha256:consume".to_string()),
        created_by: requester,
        created_at: nod::domain::time::now(),
        expires_at: nod::domain::time::now() + chrono::Duration::minutes(10),
        used_at: None,
    };
    store.create(approval_to_consume.clone()).await.unwrap();
    let consumed = client
        .approval_consume(
            &target,
            approval_to_consume.id,
            "deploy_apply",
            Some("sha256:consume"),
        )
        .await
        .unwrap();
    assert!(consumed.used_at.is_some());
    let error = client
        .approval_consume(
            &target,
            approval_to_consume.id,
            "deploy_apply",
            Some("sha256:consume"),
        )
        .await
        .unwrap_err();
    match error {
        DaemonControlError::ApprovalInvalid { reason, .. } => assert_eq!(reason, "used"),
        other => panic!("expected used, got {other:?}"),
    }

    let error = client
        .approval_request(
            &target,
            "rollback_apply",
            Some("sha256:abc"),
            "bad plan",
            None,
        )
        .await
        .unwrap_err();
    match error {
        DaemonControlError::ApprovalInvalid { reason, .. } => {
            assert_eq!(reason, "plan_unsupported")
        }
        other => panic!("expected plan_unsupported, got {other:?}"),
    }

    client.drain(&target).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), &mut task)
        .await
        .expect("daemon did not stop after drain")
        .expect("daemon task panicked")
        .expect("daemon failed");
    server.shutdown().await;
}

#[tokio::test]
async fn audit_record_list_verify_agent_and_actor_override_over_control_socket() {
    let daemon = RunningDaemon::start_runtime_only().await;
    let client = DaemonClient::new();
    let target = daemon.target();
    let base_actor = client.auth_resolve(&target).await.unwrap();

    let mut entry = nod::domain::audit::AuditEntry::new(
        "atlas",
        nod::domain::audit::AuditOperation::deploy(),
        "completed",
    )
    .with_actor(Some(base_actor.clone()));
    entry.duration_ms = Some(12);
    let first = client.audit_record(&target, &entry).await.unwrap();
    assert_eq!(first.seq, Some(1));
    assert_eq!(first.version, Some(nod::domain::audit::AUDIT_ENTRY_VERSION));
    assert_eq!(
        first.prev_hash.as_deref(),
        Some(nod::domain::audit::AUDIT_GENESIS_PREV_HASH)
    );
    assert!(first.hash.is_some());
    assert!(first.signature.is_some());
    assert_eq!(
        first.actor.as_ref().map(|actor| &actor.user),
        Some(&base_actor.user)
    );

    // Actor override is rejected instead of trusting client-supplied identity.
    let mut spoofed = entry.clone();
    spoofed.actor = Some(nod::domain::actor::Actor {
        uid: 4242,
        user: "mallory".into(),
        groups: Vec::new(),
        agent: None,
    });
    let error = client.audit_record(&target, &spoofed).await.unwrap_err();
    match error {
        DaemonControlError::Unauthorized(_) => {}
        other => panic!("expected Unauthorized, got {other:?}"),
    }

    // Agent-token actor is assigned by the daemon and recorded.
    let issued = client
        .agent_add(&target, "ci", Some(&base_actor.user))
        .await
        .unwrap();
    let token_client = DaemonClient::new().with_agent_token(Some(issued.token));
    let mut agent_entry = nod::domain::audit::AuditEntry::new(
        "boreas",
        nod::domain::audit::AuditOperation::sync(),
        "deployed",
    );
    agent_entry.actor = None;
    let signed_agent = token_client
        .audit_record(&target, &agent_entry)
        .await
        .unwrap();
    assert_eq!(
        signed_agent
            .actor
            .as_ref()
            .and_then(|actor| actor.agent.as_deref()),
        Some("ci")
    );

    let listed = client.audit_list(&target, None, Some(10)).await.unwrap();
    // The agent.add admin action is also recorded in the signed audit log.
    assert!(listed.len() >= 3);
    assert_eq!(listed[0].seq, Some(3));
    assert_eq!(listed[1].seq, Some(2));
    assert_eq!(listed[2].seq, Some(1));

    let info = client.audit_info(&target).await.unwrap();
    assert_eq!(info.algorithm, "ed25519");
    assert_eq!(info.key_id, first.key_id.clone().unwrap());
    assert_eq!(info.public_key.len(), 64);

    let verified = client.audit_verify(&target).await.unwrap();
    assert!(verified.valid, "{verified:?}");
    assert!(verified.entries >= 2);

    // Tampering with a logged entry is detected.
    let audit_path = daemon.state_dir().join("private/audit.jsonl");
    let original = std::fs::read_to_string(&audit_path).unwrap();
    let tampered = original.replacen("atlas", "atlasX", 1);
    std::fs::write(&audit_path, tampered).unwrap();
    let verified = client.audit_verify(&target).await.unwrap();
    assert!(!verified.valid);
    assert_eq!(verified.first_invalid.unwrap().reason, "hash_mismatch");
    std::fs::write(&audit_path, original).unwrap();

    daemon.stop().await;
}

#[tokio::test]
async fn handshake_errors_methods_and_oversized_frames() {
    let daemon = RunningDaemon::start().await;
    let mut client = RawClient::connect(&daemon.socket).await;

    // First request must be initialize.
    let (response, _) = client.request("status", json!({})).await;
    assert_eq!(response["error"]["code"], -32000);
    assert_eq!(response["error"]["data"]["code"], "daemon.protocol_error");

    // Malformed JSON is a parse error and the connection stays framed.
    client.send_line("{not json").await;
    let parse_error = client.read_value().await;
    assert_eq!(parse_error["error"]["code"], -32700);
    assert_eq!(parse_error["id"], Value::Null);

    // Invalid initialize params use standard invalid-params.
    let (response, _) = client
        .request("initialize", json!({ "protocol_version": "one" }))
        .await;
    assert_eq!(response["error"]["code"], -32602);

    // Version mismatch is an application error.
    let (response, _) = client
        .request(
            "initialize",
            json!({
                "protocol_version": 2,
                "client": { "name": "test", "version": "0.1" }
            }),
        )
        .await;
    assert_eq!(response["error"]["code"], -32000);
    assert_eq!(response["error"]["data"]["code"], "daemon.version_mismatch");
    assert_eq!(response["error"]["data"]["kind"], "protocol");

    // Valid initialize advertises the methods.
    let initialized = client.initialize().await;
    assert_eq!(initialized["result"]["protocol_version"], 1);
    let methods = initialized["result"]["methods"].as_array().unwrap();
    for expected in [
        "status",
        "events.read",
        "events.follow",
        "events.unsubscribe",
        "trigger",
        "pause",
        "resume",
        "reload",
        "drain",
        "ping",
    ] {
        assert!(
            methods.iter().any(|method| method == expected),
            "missing {expected}"
        );
    }

    // Unknown method and invalid params use standard codes.
    let (response, _) = client.request("events.delete", json!({})).await;
    assert_eq!(response["error"]["code"], -32601);
    let (response, _) = client.request("events.read", json!({ "after": 5 })).await;
    assert_eq!(response["error"]["code"], -32602);

    // A second initialize is a protocol error.
    let (response, _) = client
        .request(
            "initialize",
            json!({
                "protocol_version": 1,
                "client": { "name": "test", "version": "0.1" }
            }),
        )
        .await;
    assert_eq!(response["error"]["code"], -32000);
    assert_eq!(response["error"]["data"]["code"], "daemon.protocol_error");

    // Oversized frame: error response, then the connection closes.
    let stream = UnixStream::connect(&daemon.socket).await.unwrap();
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let writer = tokio::spawn(async move {
        let payload = vec![b'x'; MAX_FRAME_BYTES + 1];
        let _ = write_half.write_all(&payload).await;
        let _ = write_half.write_all(b"\n").await;
    });
    let mut reader = BufReader::new(&mut read_half);
    let frame = tokio::time::timeout(
        Duration::from_secs(10),
        read_frame(&mut reader, MAX_FRAME_BYTES + 1024),
    )
    .await
    .unwrap()
    .unwrap();
    let nod::infrastructure::control::protocol::Frame::Line(bytes) = frame else {
        panic!("expected oversized error line, got {frame:?}");
    };
    let error: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error["error"]["code"], -32600);
    let _ = writer.await;

    daemon.stop().await;
}

#[tokio::test]
async fn status_events_controls_follow_and_drain_roundtrip() {
    let mut daemon = RunningDaemon::start().await;
    let client = DaemonClient::new();
    let target = daemon.target();

    client.ping(&target).await.unwrap();
    let snapshot = client.status(&target).await.unwrap();
    assert_eq!(snapshot.schema_version, 1);
    assert_eq!(snapshot.lifecycle, Lifecycle::Running);
    assert_eq!(snapshot.activity, Activity::Idle);
    assert_eq!(snapshot.branch.as_deref(), Some("main"));
    assert_eq!(snapshot.repo.as_deref(), Some("origin/main"));

    let page = client
        .events_read(&target, None, Some(100), Some(100))
        .await
        .unwrap();
    assert!(!page.records.is_empty());
    let kinds: Vec<&str> = page
        .records
        .iter()
        .map(|record| record.event.kind())
        .collect();
    assert!(kinds.contains(&"daemon_started"));
    assert!(kinds.contains(&"cycle_started"));
    let first_cursor = EventCursor::new(page.records[0].instance_id.clone(), page.records[0].seq);
    let after = client
        .events_read(&target, Some(&first_cursor), None, Some(100))
        .await
        .unwrap();
    assert!(!after.records.is_empty());
    assert!(after
        .records
        .iter()
        .all(|record| record.seq > page.records[0].seq));
    let latest_cursor = page.next_cursor.clone().expect("journal cursor");
    let empty = client
        .events_read(&target, Some(&latest_cursor), None, Some(100))
        .await
        .unwrap();
    assert!(empty.records.is_empty());

    let tail = client
        .events_read(&target, None, Some(2), Some(100))
        .await
        .unwrap();
    assert_eq!(tail.records.len(), 2);
    assert!(tail.truncated);
    let conflict = client
        .events_read(&target, Some(&first_cursor), Some(10), Some(100))
        .await
        .unwrap_err();
    assert!(matches!(conflict, DaemonControlError::InvalidInput(_)));
    let api: nod::application::contract::ApiError = conflict.into();
    assert_eq!(api.body.code, "invalid_input");
    let too_big = client
        .events_read(&target, None, None, Some(1001))
        .await
        .unwrap_err();
    assert!(matches!(too_big, DaemonControlError::InvalidInput(_)));
    let expired_cursor = EventCursor::new("missing-instance", 99);
    let expired = client
        .events_read(&target, Some(&expired_cursor), None, Some(100))
        .await
        .unwrap_err();
    let api: nod::application::contract::ApiError = expired.into();
    assert_eq!(api.body.code, "daemon.cursor_expired");
    assert_eq!(
        api.body.kind,
        nod::application::contract::ErrorKind::NotFound
    );
    assert!(!api.body.retryable);
    assert_eq!(api.exit_code(), 2);
    let details = api.body.details.unwrap();
    assert!(details["earliest_cursor"].as_str().is_some());
    assert!(details["latest_cursor"].as_str().is_some());

    let mut subscription = client
        .events_follow(&target, Some(first_cursor))
        .await
        .unwrap();
    let outcome = client.trigger(&target).await.unwrap();
    assert_eq!(outcome, nod::domain::control::TriggerOutcome::Started);

    client.pause(&target).await.unwrap();
    let paused = client.trigger(&target).await.unwrap_err();
    assert_eq!(paused, DaemonControlError::Paused);
    client.resume(&target).await.unwrap();
    assert_eq!(client.reload(&target).await.unwrap(), 0);

    client.drain(&target).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), &mut daemon.task)
        .await
        .expect("daemon did not stop after drain")
        .expect("daemon task panicked")
        .expect("daemon failed");

    let mut followed = Vec::new();
    let mut closed = None;
    while let Some(item) = tokio::time::timeout(Duration::from_secs(5), subscription.recv())
        .await
        .unwrap()
    {
        match item {
            FollowItem::Event(record) => followed.push(record),
            FollowItem::Closed(reason) => {
                closed = Some(reason);
                break;
            }
        }
    }
    assert_eq!(closed, Some(FollowCloseReason::Shutdown));
    let kinds: Vec<&str> = followed.iter().map(|record| record.event.kind()).collect();
    assert!(kinds.contains(&"cycle_started"));
    assert!(kinds.contains(&"daemon_paused"));
    assert!(kinds.contains(&"daemon_resumed"));
    assert!(kinds.contains(&"daemon_draining"));
    assert!(kinds.contains(&"daemon_stopped"));
    let mut seqs: Vec<u64> = followed.iter().map(|record| record.seq).collect();
    seqs.dedup();
    assert_eq!(
        seqs.len(),
        followed.len(),
        "follow must not duplicate records"
    );

    if let Some(server) = daemon.server.take() {
        server.shutdown().await;
    }
    assert!(!daemon.socket.exists());
}

#[tokio::test]
async fn unsubscribe_stops_notifications() {
    let daemon = RunningDaemon::start().await;
    let mut client = RawClient::connect(&daemon.socket).await;
    let _ = client.initialize().await;

    let (response, _) = client.request("events.follow", json!({})).await;
    let subscription_id = response["result"]["subscription_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (response, _) = client.request("pause", json!({})).await;
    assert_eq!(response["result"]["paused"], true);

    // Wait for the live event notification for the subscription.
    let mut seen_event = false;
    for _ in 0..10 {
        let value = client.read_value().await;
        if value.get("method") == Some(&json!("events.event"))
            && value["params"]["subscription_id"] == subscription_id
        {
            seen_event = true;
            break;
        }
    }
    assert!(seen_event, "expected a live event notification");

    let (response, _) = client
        .request(
            "events.unsubscribe",
            json!({ "subscription_id": subscription_id }),
        )
        .await;
    assert_eq!(response["result"], json!({}));

    let (response, notifications) = client.request("resume", json!({})).await;
    assert_eq!(response["result"]["paused"], false);
    for notification in notifications {
        if notification.get("method") == Some(&json!("events.event")) {
            assert_ne!(
                notification["params"]["subscription_id"], subscription_id,
                "no notifications after unsubscribe"
            );
        }
    }

    daemon.stop().await;
}

#[tokio::test]
async fn startup_serves_starting_before_self_check_and_socket_lifecycle() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let evaluator = default_evaluator();
    evaluator.block_discover.store(true, Ordering::SeqCst);
    let (runtime, handle, lock, lock_port) = build_runtime(dir.path(), evaluator.clone(), 64);
    assert_eq!(lock_port.acquires.load(Ordering::SeqCst), 1);
    let server = DaemonServer::bind(&socket, handle.clone()).await.unwrap();
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o660);

    let task = tokio::spawn(async move { runtime.run_prepared(&lock, Some(&lock)).await });
    evaluator.entered.notified().await;

    let client = DaemonClient::new();
    let target = ResolvedDaemonTarget::Local {
        socket: socket.display().to_string(),
    };
    let snapshot = client.status(&target).await.unwrap();
    assert_eq!(snapshot.lifecycle, Lifecycle::Starting);
    let error = client.trigger(&target).await.unwrap_err();
    assert_eq!(error, DaemonControlError::Starting);

    evaluator.release.notify_one();
    for _ in 0..500 {
        let snapshot = client.status(&target).await.unwrap();
        if snapshot.lifecycle == Lifecycle::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let snapshot = client.status(&target).await.unwrap();
    assert_eq!(snapshot.lifecycle, Lifecycle::Running);

    // Concurrent connections all answer.
    let mut tasks = Vec::new();
    for _ in 0..5 {
        let client = DaemonClient::new();
        let target = target.clone();
        tasks.push(tokio::spawn(async move { client.status(&target).await }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().unwrap().lifecycle, Lifecycle::Running);
    }

    // A live socket is never removed by a second bind.
    let second = DaemonServer::bind(&socket, handle.clone()).await;
    assert!(second.is_err());
    assert!(socket.exists());

    client.drain(&target).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.shutdown().await;
    assert!(!socket.exists());

    // A dead socket file is stale and is replaced.
    let stale = dir.path().join("stale.sock");
    {
        let listener = std::os::unix::net::UnixListener::bind(&stale).unwrap();
        drop(listener);
    }
    assert!(stale.exists());
    let (runtime, handle, _lock, _) = build_runtime(dir.path(), default_evaluator(), 64);
    let server = DaemonServer::bind(&stale, handle).await.unwrap();
    assert!(stale.exists());
    server.shutdown().await;
    assert!(!stale.exists());
    drop(runtime);
}

#[tokio::test]
async fn trigger_queue_reload_busy_and_draining_over_uds() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let git = Arc::new(TestGit::blocking());
    let (runtime, handle, lock, _) =
        build_runtime_with_git(dir.path(), default_evaluator(), git.clone(), 64);
    let server = DaemonServer::bind(&socket, handle).await.unwrap();
    let mut task = tokio::spawn(async move { runtime.run_prepared(&lock, Some(&lock)).await });
    let client = DaemonClient::new();
    let target = ResolvedDaemonTarget::Local {
        socket: socket.display().to_string(),
    };

    // Wait for the initial sweep to block in git.is_dirty.
    tokio::time::timeout(Duration::from_secs(5), git.dirty_entered.notified())
        .await
        .unwrap();
    for _ in 0..500 {
        let snapshot = client.status(&target).await.unwrap();
        if snapshot.lifecycle == Lifecycle::Running
            && matches!(snapshot.activity, Activity::Sweep { .. })
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let outcome = client.trigger(&target).await.unwrap();
    assert_eq!(outcome, nod::domain::control::TriggerOutcome::Queued);

    let error = client.reload(&target).await.unwrap_err();
    let api: nod::application::contract::ApiError = error.into();
    assert_eq!(api.body.code, "daemon.busy");
    assert_eq!(api.body.details.unwrap()["activity"], "sweep");

    client.drain(&target).await.unwrap();
    let error = client.trigger(&target).await.unwrap_err();
    let api: nod::application::contract::ApiError = error.into();
    assert_eq!(api.body.code, "daemon.draining");
    assert_eq!(
        api.body.kind,
        nod::application::contract::ErrorKind::Refused
    );

    git.dirty_release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), &mut task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.shutdown().await;
    assert!(!socket.exists());
}

#[tokio::test]
async fn startup_refusal_emits_daemon_stopped_and_removes_socket() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let self_host = gitops_host("self", true, &["web-01"]);
    let other = gitops_host("other", false, &["web-01"]);
    let evaluator = Arc::new(TestEvaluator::new(vec![self_host, other]));
    let lock_port = Arc::new(TestLock::new());
    let ctx = AppContext::new(evaluator, Arc::new(NoDeployer), Arc::new(NoDeployer))
        .with_git_port(Arc::new(TestGit::new()))
        .with_sync_state(Arc::new(TestSyncState))
        .with_sync_lock(lock_port.clone())
        .with_runtime_lock(lock_port);
    let lock = ctx.sync_lock().unwrap().acquire(dir.path()).unwrap();
    let mut options = test_options(dir.path());
    options.targets = vec!["web-01".to_string()];
    sync_cycle::validate_options(&options).unwrap();
    let runtime = DaemonRuntime::new(
        ctx,
        DaemonConfig::new("/flake", options),
        Arc::new(JsonlEventLog::new(dir.path())),
        Arc::new(TokioEventBroadcast::new(64)),
    );
    let handle = runtime.handle();
    let server = DaemonServer::bind(&socket, handle).await.unwrap();
    let task = tokio::spawn(async move { runtime.run_prepared(&lock, Some(&lock)).await });
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    match result {
        Err(NodError::Refused { code, hosts, .. }) => {
            assert_eq!(code, "ownership.overlap");
            assert_eq!(hosts, vec!["other"]);
        }
        other => panic!("expected ownership refusal, got {other:?}"),
    }
    server.shutdown().await;
    assert!(!socket.exists(), "socket must be removed after refusal");
    let journal = std::fs::read_to_string(dir.path().join("shared/events.jsonl")).unwrap();
    assert!(journal.contains("\"daemon_stopped\""), "journal: {journal}");
    assert!(
        !journal.contains("\"daemon_started\""),
        "journal: {journal}"
    );
}

// Import for PermissionsExt used in the socket mode assertion.
use std::os::unix::fs::PermissionsExt;
