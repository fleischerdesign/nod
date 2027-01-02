//! CFG-5b-1 application policy tests with fake config-layer and fleet ports
//! (no real Nix).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nod_application::config_layer::{ConfigLayerService, FeatureSet};
use nod_application::context::AppContext;
use nod_application::operations::fleet::{
    deploy_apply, fleet_plan, DeployApplyInput, FleetPlanInput,
};
use nod_application::operations::{OperationsContext, TargetScope};
use nod_domain::actor::Actor;
use nod_domain::audit::AuditEntry;
use nod_domain::closure::{ClosureRequest, DeclaredClosure, TargetResult};
use nod_domain::config::{FleetDefaults, HostOverrides};
use nod_domain::config_gate::{GateAccepts, GateRecord, GateSystemRecord, GATE_SCHEMA_VERSION};
use nod_domain::config_intent::{
    environment_digest, intent_set_digest, ClosureAttribution, GateDecision, IntentDocument,
    IntentSet,
};
use nod_domain::config_layer::{
    ConfigApplyGate, EvalEnvironment, EvalLimits, LoaderFileDetection, Observation, RedactionRules,
    SourceState, SurfaceCapabilities, SurfaceQuery, SystemRef,
};
use nod_domain::config_workspace::EvidenceRecord;
use nod_domain::control::ScopeSummary;
use nod_domain::errors::NodError;
use nod_domain::gitops::{
    GitOpsAuthority, GitOpsPlan, GitOpsSource, GitOpsWaves, SourceSnapshot,
    GITOPS_PLAN_SCHEMA_VERSION,
};
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::health::DeploymentReport;
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::ports::approval_store::{
    validate_approval, Approval, ApprovalCheck, ApprovalError, ApprovalStorePort,
};
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::config_layer::{EvidenceStorePort, SourceFetchPort, SurfaceAdapterPort};
use nod_domain::ports::config_store::ConfigStorePort;
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;
use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
use nod_domain::rollout::{GitOpsRolloutPhase, GitOpsRolloutState};
use nod_domain::time::{from_unix_secs, now};

struct TestEvaluator;

#[async_trait]
impl EvaluatorPort for TestEvaluator {
    async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
        let mut alpha = HostEntity::new("alpha", "alpha", true);
        alpha.tags = vec!["edge".into()];
        alpha.roles = vec!["server".into()];
        Ok(vec![alpha])
    }

    async fn build_toplevel<'a>(
        &self,
        _: &Path,
        _: &str,
        _: Option<String>,
        _: Option<&'a BuilderHost>,
        _: bool,
    ) -> Result<PathBuf, NodError> {
        Ok(PathBuf::from("/nix/store/plan-out"))
    }

    async fn resolve_closures(
        &self,
        _: &Path,
        requests: &[ClosureRequest],
        _: bool,
    ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
        Ok(requests
            .iter()
            .map(|request| TargetResult {
                target: request.target.clone(),
                result: Ok(DeclaredClosure {
                    target: request.target.clone(),
                    drv_path: PathBuf::from("/nix/store/plan.drv"),
                    out_path: PathBuf::from("/nix/store/plan-out"),
                }),
            })
            .collect())
    }

    async fn resolve_source_snapshot(&self, _: &Path, _: &str) -> Result<SourceSnapshot, NodError> {
        Ok(SourceSnapshot {
            revision: "rev".into(),
            source_path: PathBuf::from("/tmp/fake-source"),
            digest: Some("sha256-source".into()),
            pinned: true,
        })
    }
}

struct CountingDeployer {
    deployments: Arc<AtomicUsize>,
}

#[async_trait]
impl DeployerPort for CountingDeployer {
    async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
        Ok(true)
    }

    async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
        Ok(Some(PathBuf::from("/nix/store/old")))
    }

    async fn deploy_and_activate(
        &self,
        _: &HostEntity,
        _: &Path,
        _: &str,
        _: bool,
    ) -> Result<DeploymentReport, NodError> {
        self.deployments.fetch_add(1, Ordering::SeqCst);
        Ok(DeploymentReport::healthy())
    }

    async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
        Ok(())
    }
}

struct FakeConfigStore;

#[async_trait]
impl ConfigStorePort for FakeConfigStore {
    async fn host_overrides(&self, _: &str) -> Result<HostOverrides, NodError> {
        Ok(HostOverrides::default())
    }

    async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError> {
        Ok(FleetDefaults::default())
    }

    async fn apply_to(&self, host: HostEntity) -> Result<HostEntity, NodError> {
        Ok(host)
    }
}

struct FakeSource {
    revisions: HashMap<String, IntentSet>,
}

fn source_state(revision: &str) -> SourceState {
    SourceState {
        snapshot: SourceSnapshot {
            revision: revision.to_string(),
            source_path: PathBuf::from(format!("/tmp/{revision}")),
            digest: None,
            pinned: true,
        },
        dirty: false,
        untracked_count: 0,
        untracked_included: false,
        tree: Some(format!("tree-{revision}")),
    }
}

#[async_trait]
impl SourceFetchPort for FakeSource {
    async fn resolve_revision(&self, _: &Path, rev: &str) -> Result<String, NodError> {
        Ok(rev.to_string())
    }

    async fn source_at_revision(&self, _: &Path, rev: &str) -> Result<SourceState, NodError> {
        if !self.revisions.contains_key(rev) {
            return Err(NodError::config_layer(
                "config.base_unavailable",
                format!("revision {rev} unavailable"),
            ));
        }
        Ok(source_state(rev))
    }

    async fn working_tree_source(&self, _: &Path) -> Result<SourceState, NodError> {
        Ok(source_state("rev"))
    }

    async fn read_intent_set(&self, source: &SourceState) -> Result<IntentSet, NodError> {
        self.revisions
            .get(&source.snapshot.revision)
            .cloned()
            .ok_or_else(|| {
                NodError::config_layer(
                    "config.intent_invalid",
                    format!("no intents for {}", source.snapshot.revision),
                )
            })
    }
}

struct FakeEvidence {
    record: GateRecord,
}

#[async_trait]
impl EvidenceStorePort for FakeEvidence {
    async fn put(&self, _: &Path, _: &EvidenceRecord) -> Result<(), NodError> {
        Ok(())
    }
    async fn get(&self, _: &Path, _: &str) -> Result<Option<EvidenceRecord>, NodError> {
        Ok(None)
    }
    async fn remove(&self, _: &Path, _: &str) -> Result<(), NodError> {
        Ok(())
    }
    async fn list_gates(&self, _: &Path) -> Result<Vec<GateRecord>, NodError> {
        Ok(vec![self.record.clone()])
    }
    async fn get_gate(&self, _: &Path, digest: &str) -> Result<Option<GateRecord>, NodError> {
        Ok((self.record.gate_digest == digest).then(|| self.record.clone()))
    }
}

struct FakeSurface {
    env: EvalEnvironment,
}

#[async_trait]
impl SurfaceAdapterPort for FakeSurface {
    fn surface_id(&self) -> &str {
        "nixos"
    }
    fn capabilities(&self) -> SurfaceCapabilities {
        SurfaceCapabilities {
            base_view: false,
            structural_marker: false,
            per_instance_origin: false,
            structured_types: true,
            hidden_systems: false,
        }
    }
    fn loader_file_detection(&self, _: &SourceState) -> LoaderFileDetection {
        LoaderFileDetection::Missing
    }
    async fn eval_environment(&self, _: &SourceState) -> Result<EvalEnvironment, NodError> {
        Ok(self.env.clone())
    }
    async fn discover_systems(
        &self,
        _: &SourceState,
        _: &EvalEnvironment,
    ) -> Result<Vec<SystemRef>, NodError> {
        Err(NodError::internal("not used"))
    }
    async fn query(
        &self,
        _: &SourceState,
        _: &SystemRef,
        _: &SurfaceQuery,
        _: &EvalEnvironment,
        _: bool,
    ) -> Result<Observation, NodError> {
        Err(NodError::internal("not used"))
    }
}

struct MemoryApprovals {
    approvals: Mutex<Vec<Approval>>,
}

#[async_trait]
impl ApprovalStorePort for MemoryApprovals {
    async fn create(&self, approval: Approval) -> Result<(), NodError> {
        self.approvals.lock().unwrap().push(approval);
        Ok(())
    }

    async fn consume(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
        let mut approvals = self.approvals.lock().unwrap();
        let approval = approvals
            .iter_mut()
            .find(|entry| entry.id == check.approval_id)
            .ok_or_else(|| ApprovalError::NotFound(check.approval_id.to_string()))?;
        validate_approval(approval, &check)?;
        approval.used_at = Some(check.now);
        Ok(approval.clone())
    }

    async fn list(&self) -> Result<Vec<Approval>, NodError> {
        Ok(self.approvals.lock().unwrap().clone())
    }
}

struct MemoryRolloutStore {
    state: Mutex<Option<GitOpsRolloutState>>,
}

fn completed_rollout(revision: &str) -> GitOpsRolloutState {
    let plan = GitOpsPlan {
        schema_version: GITOPS_PLAN_SCHEMA_VERSION,
        action: "switch".into(),
        revision: revision.into(),
        source: GitOpsSource {
            remote: "origin".into(),
            branch: "main".into(),
            revision: revision.into(),
            source_path: "/nix/store/source".into(),
            digest: None,
            pinned: true,
        },
        scope: ScopeSummary::default(),
        targets: Vec::new(),
        build_groups: Vec::new(),
        distribution: Vec::new(),
        waves: GitOpsWaves {
            strategy: "all".into(),
            batch_size: 0,
            concurrency: 1,
            fail_fast: false,
            auto_rollback: false,
            canary_host: None,
            canary_hold_secs: 0,
            require_canary_healthy: false,
            last_hosts: Vec::new(),
            waves: Vec::new(),
        },
        authority: GitOpsAuthority::default(),
        distributed_build: None,
        integrations: Vec::new(),
        config_gate: None,
        plan_hash: String::new(),
    };
    let mut state = GitOpsRolloutState::from_plan(&plan, from_unix_secs(1_700_000_000));
    state.phase = GitOpsRolloutPhase::Completed;
    state.revision = revision.into();
    state
}

#[async_trait]
impl GitOpsRolloutStatePort for MemoryRolloutStore {
    async fn load(&self) -> Result<Option<GitOpsRolloutState>, NodError> {
        Ok(self.state.lock().unwrap().clone())
    }
    async fn save(&self, state: &GitOpsRolloutState) -> Result<(), NodError> {
        *self.state.lock().unwrap() = Some(state.clone());
        Ok(())
    }
    async fn reset(&self) -> Result<(), NodError> {
        *self.state.lock().unwrap() = None;
        Ok(())
    }
}

#[derive(Default)]
struct MemoryAuditStore {
    entries: Mutex<Vec<AuditEntry>>,
}

#[async_trait]
impl AuditStorePort for MemoryAuditStore {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        self.entries.lock().unwrap().push(entry);
        Ok(())
    }

    async fn entries(
        &self,
        _: Option<String>,
        _: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        Ok(self.entries.lock().unwrap().clone())
    }
}

fn doc(id: &str, path: &str, value: bool) -> IntentDocument {
    let raw = serde_json::json!({
        "schema_version": 1,
        "id": id,
        "surface": "nixos",
        "scope": {"systems": ["alpha"]},
        "path": path.split('.').collect::<Vec<_>>(),
        "op": "set",
        "value": {"kind": "literal", "data": value},
        "reason": "test",
        "actor": "tester",
    });
    IntentDocument::from_json_value(&raw).unwrap()
}

fn environment() -> EvalEnvironment {
    EvalEnvironment {
        schema_version: 1,
        flavour: "lix".to_string(),
        version: "2.95.4".to_string(),
        system: "x86_64-linux".to_string(),
        features: Vec::new(),
        pure: true,
        impure: false,
        ifd_allowed: false,
        allowed_uris_digest: None,
        settings_digest: "digest".to_string(),
        loader_version: None,
        query_protocol_version: 1,
        flake_config_accepted: false,
    }
}

struct Fixture {
    ctx: OperationsContext,
    approvals: Arc<MemoryApprovals>,
    audit: Arc<MemoryAuditStore>,
    deployments: Arc<AtomicUsize>,
    plan_hash: String,
    record: GateRecord,
}

async fn fixture(policy_toml: &str, gate_required: bool) -> Fixture {
    let base = IntentSet::from_documents(vec![
        doc("keep", "keep.opt", true),
        doc("nginx", "services.nginx.enable", true),
        doc("boot", "boot.loader", false),
    ])
    .unwrap();
    let revision = IntentSet::from_documents(vec![
        doc("keep", "keep.opt", true),
        doc("nginx", "services.nginx.enable", true),
        doc("boot", "boot.loader", true),
        doc("svc", "other.opt", true),
    ])
    .unwrap();
    let env = environment();
    let record = GateRecord {
        schema_version: GATE_SCHEMA_VERSION,
        base_commit: "base".into(),
        base_tree: "base-tree".into(),
        revision_commit: "rev".into(),
        revision_tree: "revision-tree".into(),
        loader_version: None,
        loader_digest: None,
        lock_digest: "none".into(),
        environment_digest: environment_digest(&env),
        intent_set_digest: intent_set_digest(&revision),
        changed_ids: vec!["boot".into(), "svc".into()],
        in_scope_systems: vec!["alpha".into()],
        systems: vec![GateSystemRecord {
            system: "alpha".into(),
            drv_path: Some("/nix/store/plan.drv".into()),
            in_scope: true,
            attribution: ClosureAttribution::Unchanged,
        }],
        accepts: GateAccepts::default(),
        decision: GateDecision {
            required: Vec::new(),
            satisfied: true,
            blocking: Vec::new(),
        },
        created: from_unix_secs(1_700_000_000),
        actor: "tester".into(),
        gate_digest: String::new(),
    }
    .stamped();
    let revisions = HashMap::from([
        ("base".to_string(), base),
        ("rev".to_string(), revision.clone()),
    ]);
    let service = ConfigLayerService::new(
        Arc::new(FakeSource { revisions }),
        vec![Arc::new(FakeSurface { env: env.clone() })],
        "nod/intents",
        EvalLimits::default(),
    )
    .with_evidence_store(Arc::new(FakeEvidence {
        record: record.clone(),
    }))
    .with_redaction_rules(RedactionRules::default());
    let approvals = Arc::new(MemoryApprovals {
        approvals: Mutex::new(Vec::new()),
    });
    let audit = Arc::new(MemoryAuditStore::default());
    let deployments = Arc::new(AtomicUsize::new(0));
    let actor = Actor {
        uid: 1001,
        user: "bob".into(),
        groups: vec!["ops".into()],
        agent: None,
    };
    let policy = PolicySet::from_document(PolicyDocument::from_toml_str(policy_toml).unwrap());
    let rollout = Arc::new(MemoryRolloutStore {
        state: Mutex::new(Some(completed_rollout("base"))),
    });
    let mut app = AppContext::new(
        Arc::new(TestEvaluator),
        Arc::new(CountingDeployer {
            deployments: deployments.clone(),
        }),
        Arc::new(CountingDeployer {
            deployments: deployments.clone(),
        }),
    )
    .with_features(FeatureSet::with_config_layer())
    .with_config_layer(Arc::new(service))
    .with_config_store(Arc::new(FakeConfigStore))
    .with_gitops_rollout(rollout)
    .with_audit_store(audit.clone() as Arc<dyn AuditStorePort>)
    .with_actor(actor);
    if gate_required {
        app = app.with_config_apply_gate(ConfigApplyGate::Required);
    }
    let ctx = OperationsContext::new(Arc::new(app), Path::new("/repo"))
        .with_actor(Actor {
            uid: 1001,
            user: "bob".into(),
            groups: vec!["ops".into()],
            agent: None,
        })
        .with_policy(Some(Arc::new(policy)))
        .with_approvals(Some(approvals.clone() as Arc<dyn ApprovalStorePort>))
        .with_audit_store(Some(audit.clone() as Arc<dyn AuditStorePort>));
    let plan = fleet_plan(
        &ctx,
        FleetPlanInput {
            scope: TargetScope::from_host("alpha"),
            action: None,
        },
    )
    .await;
    let plan_hash = plan
        .as_ref()
        .map(|plan| plan.plan_hash.clone())
        .unwrap_or_default();
    Fixture {
        ctx,
        approvals,
        audit,
        deployments,
        plan_hash,
        record,
    }
}

const RESTRICTED_POLICY: &str = r#"version = 2
default = "allow"
approvers = ["user:alice"]

[[rules]]
id = "apply-boot-approval"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "require_approval"
option_paths = ["boot.*"]
"#;

fn deploy_input(plan_hash: Option<String>, approval_id: Option<String>) -> DeployApplyInput {
    DeployApplyInput {
        scope: TargetScope::from_host("alpha"),
        action: None,
        strategy: None,
        batch_size: None,
        concurrency: None,
        fail_fast: None,
        auto_rollback: None,
        plan_hash,
        approval_id,
        canary_hold_secs: 0,
        require_canary_healthy: false,
    }
}

#[tokio::test]
async fn deploy_apply_v2_restricted_rule_requires_plan_bound_approval() {
    let fixture = fixture(RESTRICTED_POLICY, true).await;
    assert!(fixture.plan_hash.starts_with("sha256:"));
    let refused = deploy_apply(&fixture.ctx, deploy_input(None, None))
        .await
        .unwrap_err();
    assert_eq!(refused.body.code, "policy.approval_required");
    assert_eq!(refused.exit_code(), 3);
    assert_eq!(fixture.deployments.load(Ordering::SeqCst), 0);

    let approval_created = now();
    let approver = Actor {
        uid: 1000,
        user: "alice".into(),
        groups: Vec::new(),
        agent: None,
    };
    let approval = Approval {
        id: uuid::Uuid::new_v4(),
        capability: "deploy_apply".into(),
        plan_hash: Some(fixture.plan_hash.clone()),
        created_by: approver,
        created_at: approval_created,
        expires_at: approval_created + chrono::Duration::hours(1),
        used_at: None,
    };
    ApprovalStorePort::create(fixture.approvals.as_ref(), approval.clone())
        .await
        .unwrap();
    let output = deploy_apply(
        &fixture.ctx,
        deploy_input(
            Some(fixture.plan_hash.clone()),
            Some(approval.id.to_string()),
        ),
    )
    .await
    .unwrap();
    assert_eq!(output.outcomes.len(), 1);
    assert!(output.outcomes[0].ok);
    assert_eq!(fixture.deployments.load(Ordering::SeqCst), 1);

    // The approval was consumed once.
    let stored = ApprovalStorePort::list(fixture.approvals.as_ref())
        .await
        .unwrap();
    assert!(stored[0].used_at.is_some());
    assert_eq!(fixture.deployments.load(Ordering::SeqCst), 1);

    // Deploy entries plus one governed apply audit entry in the v5 shape.
    let entries = AuditStorePort::entries(fixture.audit.as_ref(), None, None)
        .await
        .unwrap();
    assert!(entries
        .iter()
        .any(|entry| entry.operation.as_str() == "deploy"));
    let apply_entry = entries
        .iter()
        .find(|entry| entry.operation.as_str() == "config")
        .expect("governed apply audit entry");
    assert_eq!(apply_entry.outcome, "applied");
    assert_eq!(apply_entry.host, "local");
    assert_eq!(apply_entry.capability.as_deref(), Some("deploy_apply"));
    assert_eq!(apply_entry.revision.as_deref(), Some("rev"));
    let approval_id = approval.id.to_string();
    assert_eq!(
        apply_entry.approval_id.as_deref(),
        Some(approval_id.as_str())
    );
    assert_eq!(
        apply_entry.run_id.as_ref().map(|run| run.as_str()),
        Some(output.run_id.as_str())
    );
    let detail = apply_entry.detail.as_deref().expect("apply audit detail");
    assert!(detail.len() <= 4096);
    let detail: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(detail["gate_digest"], fixture.record.gate_digest);
    assert_eq!(detail["plan_hash"], fixture.plan_hash);
    assert_eq!(detail["base_revision"], "base");
    assert_eq!(detail["revision"], "rev");
    assert_eq!(
        detail["intent_set_digest"],
        fixture.record.intent_set_digest
    );
    assert_eq!(detail["changed_ids"], serde_json::json!(["boot", "svc"]));
    assert_eq!(detail["surface"], "nixos");
    assert_eq!(detail["systems"], serde_json::json!(["alpha"]));
    assert_eq!(
        detail["paths"],
        serde_json::json!(["boot.loader", "other.opt"])
    );
    assert_eq!(detail["subject_basis"], "delta");
    assert_eq!(detail["truncated"], false);
}

#[tokio::test]
async fn deploy_apply_v2_restricted_rule_without_gate_fails_closed() {
    let fixture = fixture(RESTRICTED_POLICY, false).await;
    assert!(fixture.ctx.policy_uses_v2());
    let error = deploy_apply(&fixture.ctx, deploy_input(None, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.policy_subject_unavailable");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(fixture.deployments.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn deploy_apply_v2_wildcard_restricted_rule_fails_closed() {
    let policy = r#"version = 2
default = "allow"
[[rules]]
id = "global-restricted"
actors = ["*"]
capabilities = ["*"]
effect = "require_approval"
option_paths = ["boot.*"]
"#;
    let fixture = fixture(policy, false).await;
    let error = deploy_apply(&fixture.ctx, deploy_input(None, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.policy_subject_unavailable");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(fixture.deployments.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn deploy_apply_v2_delta_subject_matches_only_changed_paths() {
    // The restricted rule targets an unchanged revision path; the delta
    // subject excludes it, so the apply is allowed without approval.
    let policy = r#"version = 2
default = "allow"
[[rules]]
id = "nginx-deny"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "deny"
option_paths = ["services.nginx.*"]
"#;
    let fixture = fixture(policy, true).await;
    let output = deploy_apply(&fixture.ctx, deploy_input(None, None))
        .await
        .unwrap();
    assert_eq!(output.outcomes.len(), 1);
    assert!(output.outcomes[0].ok);
    assert_eq!(fixture.deployments.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.record.changed_ids,
        vec!["boot".to_string(), "svc".to_string()]
    );
}
