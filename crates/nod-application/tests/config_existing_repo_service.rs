//! CFG-4a application tests with fake source/surface/repo/evidence ports.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use nod_application::config_layer::{ConfigLayerService, FeatureSet};
use nod_application::context::AppContext;
use nod_application::operations::config::{
    config_commit, config_export, config_freeze, config_handover, config_init, config_propose,
    ConfigCommitInput, ConfigExportInput, ConfigFreezeInput, ConfigHandoverInput, ConfigInitInput,
    ConfigProposeInput, ProposeChangeInput, ProposeOp,
};
use nod_application::operations::OperationsContext;
use nod_domain::actor::Actor;
use nod_domain::audit::AuditEntry;
use nod_domain::config_handover::HandoverKind;
use nod_domain::config_intent::{
    base_digest, expected_markers, intent_set_digest, AdmissibilityObservation, IntentDocument,
    IntentId, IntentOp, IntentScope, IntentSet, IntentValue, IntentWrite, ProposeOutcome,
    RestoreReport, WriteReceipt,
};
use nod_domain::config_layer::{
    Definition, DefinitionOwner, EvalEnvironment, EvalLimits, LoaderFileDetection,
    LoaderInfoObservation, MarkerObservation, ModuleGraphEntry, ModuleGraphObservation,
    Observation, ObservationSummary, OptionDescriptor, OptionPath, OriginStatus,
    PackageValueObservation, SourceState, SurfaceCapabilities, SurfaceQuery,
    SystemClosureObservation, SystemRef, ValueRepr,
};
use nod_domain::config_workspace::{
    CommitIntentDiff, CommitReceipt, CommitSpec, CommitTarget, EvidenceRecord, HeadRef,
    InitOutcome, RevInfo, WorkspaceWrite,
};
use nod_domain::errors::NodError;
use nod_domain::gitops::SourceSnapshot;
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::ports::approval_store::{
    validate_approval, Approval, ApprovalCheck, ApprovalError, ApprovalStorePort,
};
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::config_layer::{
    EvidenceStorePort, IntentLockGuard, IntentRecord, IntentRepoPort, IntentScan, SourceFetchPort,
    SurfaceAdapterPort,
};
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;
use nod_domain::time::{now, Timestamp};

struct NoEvaluator;
#[async_trait]
impl EvaluatorPort for NoEvaluator {
    async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
        let mut alpha = HostEntity::new("alpha", "alpha", false);
        alpha.tags = vec!["edge".into()];
        alpha.roles = vec!["server".into()];
        let mut beta = HostEntity::new("beta", "beta", false);
        beta.tags = vec!["core".into()];
        beta.roles = vec!["server".into()];
        Ok(vec![alpha, beta])
    }
    async fn build_toplevel<'a>(
        &self,
        _: &Path,
        _: &str,
        _: Option<String>,
        _: Option<&'a BuilderHost>,
        _: bool,
    ) -> Result<PathBuf, NodError> {
        Err(NodError::internal("not used"))
    }
}
struct NoDeployer;
#[async_trait]
impl DeployerPort for NoDeployer {
    async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
        Err(NodError::internal("not used"))
    }
    async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
        Err(NodError::internal("not used"))
    }
    async fn deploy_and_activate(
        &self,
        _: &HostEntity,
        _: &Path,
        _: &str,
        _: bool,
    ) -> Result<nod_domain::health::DeploymentReport, NodError> {
        Err(NodError::internal("not used"))
    }
    async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
        Err(NodError::internal("not used"))
    }
}

#[derive(Default, Clone)]
struct WriteMutation {
    change_closure: Vec<String>,
    add_assertions: HashMap<String, Vec<String>>,
}

struct State {
    systems: Vec<String>,
    anchors: bool,
    anchor_system: HashMap<String, String>,
    marker_override: Option<Vec<String>>,
    loader: LoaderFileDetection,
    current_set: IntentSet,
    base_set: IntentSet,
    dirty: bool,
    current_rev: String,
    revision: u32,
    closures: HashMap<(String, String), (Option<String>, Vec<String>)>,
    mutation: WriteMutation,
    head_commit: String,
    head_tree: String,
    head_parents: Vec<String>,
    branch: Option<String>,
    branch_tips: HashMap<String, RevInfo>,
    index_tree_value: String,
    tracked_clean: bool,
    evidence: BTreeMap<String, EvidenceRecord>,
    evidence_puts: u32,
    lock_calls: u32,
    lock_busy: bool,
    write_calls: u32,
    write_paths_calls: u32,
    restore_calls: u32,
    restore_fail: bool,
    write_error: Option<NodError>,
    preflight_error: Option<NodError>,
    commit_calls: u32,
    committed_specs: Vec<CommitSpec>,
    undo_diff: Option<CommitIntentDiff>,
    pending_restore: Option<(LoaderFileDetection, IntentSet, bool, String, u32)>,
    restored_paths: Vec<String>,
    path_tracked: bool,
    module_graph_present: bool,
    module_graph_error: Option<NodError>,
    module_files: Vec<String>,
    option_paths_q: Option<Vec<OptionPath>>,
    option_paths_v: Option<Vec<OptionPath>>,
    package_q: Option<PackageValueObservation>,
    package_v: Option<PackageValueObservation>,
    admissibility_error: Option<NodError>,
    read_intents_error: Option<NodError>,
    commit_error: Option<NodError>,
}

impl State {
    fn new() -> Self {
        Self {
            systems: vec!["alpha".into(), "beta".into()],
            anchors: true,
            anchor_system: HashMap::new(),
            marker_override: None,
            loader: LoaderFileDetection::Canonical {
                version: "2".into(),
                digest: "loader-digest".into(),
            },
            current_set: IntentSet::new(),
            base_set: IntentSet::new(),
            dirty: false,
            current_rev: "r0".into(),
            revision: 0,
            closures: HashMap::new(),
            mutation: WriteMutation::default(),
            head_commit: "head-commit".into(),
            head_tree: "head-tree".into(),
            head_parents: Vec::new(),
            branch: Some("main".into()),
            branch_tips: HashMap::new(),
            index_tree_value: "proven-tree".into(),
            tracked_clean: true,
            evidence: BTreeMap::new(),
            evidence_puts: 0,
            lock_calls: 0,
            lock_busy: false,
            write_calls: 0,
            write_paths_calls: 0,
            restore_calls: 0,
            restore_fail: false,
            write_error: None,
            preflight_error: None,
            commit_calls: 0,
            committed_specs: Vec::new(),
            undo_diff: None,
            pending_restore: None,
            restored_paths: Vec::new(),
            path_tracked: true,
            module_graph_present: true,
            module_graph_error: None,
            module_files: Vec::new(),
            option_paths_q: None,
            option_paths_v: None,
            package_q: None,
            package_v: None,
            admissibility_error: None,
            read_intents_error: None,
            commit_error: None,
        }
    }

    fn begin_write(&mut self) {
        self.pending_restore = Some((
            self.loader.clone(),
            self.current_set.clone(),
            self.dirty,
            self.current_rev.clone(),
            self.revision,
        ));
    }

    fn finish_write(&mut self) {
        self.revision += 1;
        self.current_rev = format!("r{}", self.revision);
        self.dirty = true;
        let rev = self.current_rev.clone();
        let mutation = std::mem::take(&mut self.mutation);
        for system in &self.systems {
            let mut drv = format!("/nix/store/{system}.drv");
            let mut assertions = Vec::new();
            if mutation.change_closure.contains(system) {
                drv = format!("/nix/store/{system}-changed.drv");
            }
            if let Some(extra) = mutation.add_assertions.get(system) {
                assertions.extend(extra.clone());
            }
            if mutation.change_closure.contains(system) || !assertions.is_empty() {
                self.closures
                    .insert((rev.clone(), system.clone()), (Some(drv), assertions));
            }
        }
        if self.anchors {
            // Anchors remain; loader changes are tracked by `loader`.
        }
    }
}

#[derive(Clone)]
struct Shared(Arc<Mutex<State>>);
impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
}

fn document(id: &str, path: &[&str], data: Value, systems: &[&str]) -> IntentDocument {
    IntentDocument {
        schema_version: 1,
        id: IntentId::parse(id).unwrap(),
        surface: "nixos".into(),
        scope: IntentScope::new(systems.iter().map(|s| s.to_string()).collect()),
        path: Some(
            OptionPath::new(path.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
        ),
        op: IntentOp::Set,
        value: Some(IntentValue::literal(data)),
        reason: "seed reason".into(),
        actor: "user:test".into(),
        order: None,
        provenance: None,
        module: None,
        freeze: None,
    }
}

fn evidence_record(digest: &str, head: &str, tree: &str, touched: &[&str]) -> EvidenceRecord {
    EvidenceRecord {
        schema_version: 1,
        proposal_digest: digest.into(),
        operation: "propose".into(),
        reason: "why".into(),
        head_commit: head.into(),
        proven_tree: tree.into(),
        touched_paths: touched.iter().map(|s| s.to_string()).collect(),
        intent_set_digest: "set-digest".into(),
        loader_digest: "loader-digest".into(),
        lock_digest: "lock-digest".into(),
        environment_digest: "env-digest".into(),
        gate: nod_domain::config_intent::GateDecision {
            required: vec!["schema_syntax".into()],
            satisfied: true,
            blocking: Vec::new(),
        },
        reverts: Vec::new(),
        actor: "user:test".into(),
        created: nod_domain::time::now(),
        patch_digest: None,
    }
}

struct FakeSource(Shared);
#[async_trait]
impl SourceFetchPort for FakeSource {
    async fn resolve_revision(&self, _: &Path, rev: &str) -> Result<String, NodError> {
        if rev == "HEAD" {
            Ok(self.0.lock().head_commit.clone())
        } else if rev.is_empty() {
            Err(NodError::config_layer(
                "config.base_unavailable",
                "empty revision",
            ))
        } else {
            Ok(rev.to_string())
        }
    }
    async fn source_at_revision(&self, _: &Path, _rev: &str) -> Result<SourceState, NodError> {
        Ok(SourceState {
            snapshot: SourceSnapshot {
                revision: "base".into(),
                source_path: PathBuf::from("/tmp/fake-existing"),
                digest: Some("digest-base".into()),
                pinned: true,
            },
            dirty: false,
            untracked_count: 0,
            untracked_included: false,
            tree: Some(self.0.lock().head_tree.clone()),
        })
    }
    async fn working_tree_source(&self, _: &Path) -> Result<SourceState, NodError> {
        let state = self.0.lock();
        Ok(SourceState {
            snapshot: SourceSnapshot {
                revision: state.current_rev.clone(),
                source_path: PathBuf::from("/tmp/fake-existing"),
                digest: Some(format!("digest-{}", state.current_rev)),
                pinned: false,
            },
            dirty: state.dirty,
            untracked_count: 0,
            untracked_included: false,
            tree: if state.dirty {
                None
            } else {
                Some(state.head_tree.clone())
            },
        })
    }
    async fn head_revision(&self, _: &Path) -> Result<Option<String>, NodError> {
        Ok(Some(self.0.lock().head_commit.clone()))
    }
    async fn lock_digest(&self, _: &SourceState) -> Result<String, NodError> {
        Ok("lock-digest".into())
    }
    async fn read_intent_set(&self, source: &SourceState) -> Result<IntentSet, NodError> {
        let state = self.0.lock();
        if let Some(error) = state.read_intents_error.clone() {
            return Err(error);
        }
        Ok(if source.snapshot.revision == "base" {
            state.base_set.clone()
        } else {
            state.current_set.clone()
        })
    }
    async fn scan_intents(&self, _: &Path) -> Result<Option<IntentScan>, NodError> {
        let state = self.0.lock();
        let intents = state
            .current_set
            .iter()
            .map(|(_, doc)| IntentRecord {
                id: doc.id.as_str().to_string(),
                systems: Some(doc.scope.systems.clone()),
            })
            .collect();
        Ok(Some(IntentScan { intents }))
    }
}

struct LockGuard;
impl IntentLockGuard for LockGuard {}

struct FakeRepo(Shared);
#[async_trait]
impl IntentRepoPort for FakeRepo {
    async fn lock(
        &self,
        _repo: &Path,
        _timeout: Duration,
    ) -> Result<Box<dyn IntentLockGuard>, NodError> {
        let mut state = self.0.lock();
        state.lock_calls += 1;
        if state.lock_busy {
            return Err(NodError::config_layer(
                "config.workspace_locked",
                "workspace locked",
            ));
        }
        Ok(Box::new(LockGuard))
    }
    async fn read_intents(&self, source: &SourceState) -> Result<IntentSet, NodError> {
        let state = self.0.lock();
        if let Some(error) = state.read_intents_error.clone() {
            return Err(error);
        }
        Ok(if source.snapshot.revision == "base" {
            state.base_set.clone()
        } else {
            state.current_set.clone()
        })
    }
    async fn preflight(&self, _repo: &Path, _paths: &[String]) -> Result<(), NodError> {
        match self.0.lock().preflight_error.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    async fn path_tracked(&self, _repo: &Path, _path: &str) -> Result<bool, NodError> {
        Ok(self.0.lock().path_tracked)
    }
    async fn write(&self, _repo: &Path, writes: &[IntentWrite]) -> Result<WriteReceipt, NodError> {
        let mut state = self.0.lock();
        state.write_calls += 1;
        if let Some(error) = state.write_error.clone() {
            return Err(error);
        }
        state.begin_write();
        for write in writes {
            match &write.document {
                Some(doc) => {
                    state.current_set.set_document(doc.clone());
                }
                None => {
                    state.current_set.documents.remove(&write.id);
                }
            }
        }
        state.finish_write();
        let staged = writes
            .iter()
            .map(|write| format!("nod/intents/{}", write.id.file_name()))
            .collect();
        Ok(WriteReceipt {
            entries: Vec::new(),
            staged,
        })
    }
    async fn restore(
        &self,
        _repo: &Path,
        _receipt: &WriteReceipt,
    ) -> Result<RestoreReport, NodError> {
        let mut state = self.0.lock();
        state.restore_calls += 1;
        if state.restore_fail {
            return Err(NodError::config_layer(
                "config.restore_failed",
                "restore failed",
            ));
        }
        if let Some((loader, set, dirty, rev, revision)) = state.pending_restore.take() {
            state.loader = loader;
            state.current_set = set;
            state.dirty = dirty;
            state.current_rev = rev;
            state.revision = revision;
        }
        Ok(RestoreReport::default())
    }
    async fn status_fingerprint(
        &self,
        _repo: &Path,
        _exclude: &[String],
    ) -> Result<String, NodError> {
        Ok("fp".into())
    }
    async fn write_paths(
        &self,
        _repo: &Path,
        writes: &[WorkspaceWrite],
    ) -> Result<WriteReceipt, NodError> {
        let mut state = self.0.lock();
        state.write_paths_calls += 1;
        if let Some(error) = state.write_error.clone() {
            return Err(error);
        }
        state.begin_write();
        for write in writes {
            if write.path.is_loader() {
                match &write.content {
                    Some(bytes) => {
                        if String::from_utf8_lossy(bytes).starts_with("# nod frozen module v1") {
                            state.loader = LoaderFileDetection::Frozen {
                                digest: "frozen-digest".into(),
                            };
                        } else {
                            state.loader = LoaderFileDetection::Canonical {
                                version: "2".into(),
                                digest: "loader-digest".into(),
                            };
                        }
                    }
                    None => state.loader = LoaderFileDetection::Missing,
                }
            } else if let Some(id) = write.path.intent_id() {
                match &write.content {
                    Some(bytes) => {
                        let raw = String::from_utf8_lossy(bytes).to_string();
                        if let Ok(doc) = IntentDocument::from_json_str(&raw) {
                            state.current_set.set_document(doc);
                        }
                    }
                    None => {
                        state.current_set.documents.remove(&id);
                    }
                }
            }
        }
        state.finish_write();
        let mut staged: Vec<String> = writes
            .iter()
            .map(|write| write.path.as_str().to_string())
            .collect();
        staged.sort();
        Ok(WriteReceipt {
            entries: Vec::new(),
            staged,
        })
    }
    async fn index_tree(&self, _repo: &Path) -> Result<String, NodError> {
        Ok(self.0.lock().index_tree_value.clone())
    }
    async fn head_ref(&self, _repo: &Path) -> Result<HeadRef, NodError> {
        let state = self.0.lock();
        Ok(HeadRef {
            commit: state.head_commit.clone(),
            branch: state.branch.clone(),
        })
    }
    async fn tracked_clean_except(
        &self,
        _repo: &Path,
        _paths: &[String],
    ) -> Result<bool, NodError> {
        Ok(self.0.lock().tracked_clean)
    }
    async fn commit(&self, _repo: &Path, spec: &CommitSpec) -> Result<CommitReceipt, NodError> {
        let mut state = self.0.lock();
        state.commit_calls += 1;
        state.committed_specs.push(spec.clone());
        if let Some(error) = state.commit_error.clone() {
            return Err(error);
        }
        match &spec.target {
            CommitTarget::CurrentBranch => {
                if state.head_commit != spec.head {
                    return Err(NodError::config_layer("config.head_moved", "head moved"));
                }
                let branch = state.branch.clone().ok_or_else(|| {
                    NodError::config_layer("config.head_detached", "detached HEAD")
                })?;
                state.head_commit = format!("commit-{}", state.commit_calls);
                state.head_tree = spec.tree.clone();
                state.head_parents = vec![spec.head.clone()];
                Ok(receipt_from_spec(spec, Some(branch), false))
            }
            CommitTarget::NewBranch(branch) => {
                let ref_name = branch.ref_name();
                if state.branch_tips.contains_key(&ref_name) {
                    return Err(NodError::config_layer(
                        "config.branch_exists",
                        "branch exists",
                    ));
                }
                let commit_id = format!("commit-{}", state.commit_calls);
                state.branch_tips.insert(
                    ref_name,
                    RevInfo {
                        commit: commit_id,
                        tree: spec.tree.clone(),
                        parents: vec![spec.head.clone()],
                    },
                );
                Ok(receipt_from_spec(
                    spec,
                    Some(branch.as_str().to_string()),
                    true,
                ))
            }
        }
    }
    async fn restore_to_head(&self, _repo: &Path, paths: &[String]) -> Result<(), NodError> {
        let mut state = self.0.lock();
        state.restored_paths.extend(paths.iter().cloned());
        Ok(())
    }
    async fn commit_intent_diff(
        &self,
        _repo: &Path,
        _rev: &str,
    ) -> Result<CommitIntentDiff, NodError> {
        self.0
            .lock()
            .undo_diff
            .clone()
            .ok_or_else(|| NodError::config_layer("config.undo_unsupported", "undo unsupported"))
    }
    async fn rev_info(&self, _repo: &Path, rev: &str) -> Result<RevInfo, NodError> {
        let state = self.0.lock();
        if rev == "HEAD" || rev == state.head_commit {
            return Ok(RevInfo {
                commit: state.head_commit.clone(),
                tree: state.head_tree.clone(),
                parents: state.head_parents.clone(),
            });
        }
        if let Some(info) = state.branch_tips.get(rev) {
            return Ok(info.clone());
        }
        Err(NodError::config_layer(
            "config.repository_unsupported",
            "unknown revision",
        ))
    }
}

fn receipt_from_spec(
    spec: &CommitSpec,
    branch: Option<String>,
    branch_created: bool,
) -> CommitReceipt {
    CommitReceipt {
        schema_version: 1,
        commit: "commit".into(),
        tree: spec.tree.clone(),
        branch,
        branch_created,
        proposal_digest: spec.proposal_digest.clone(),
        intent_set_digest: spec.intent_set_digest.clone(),
        operation: spec.operation.clone(),
        reverts: spec.reverts.clone(),
        touched_paths: spec.touched_paths.clone(),
        restored: false,
        recovered: false,
        message: spec.message.clone(),
        warnings: Vec::new(),
    }
}

struct FakeEvidence(Shared);
#[async_trait]
impl EvidenceStorePort for FakeEvidence {
    async fn put(&self, _repo: &Path, record: &EvidenceRecord) -> Result<(), NodError> {
        let mut state = self.0.lock();
        state.evidence_puts += 1;
        state
            .evidence
            .insert(record.proposal_digest.clone(), record.clone());
        Ok(())
    }
    async fn get(&self, _repo: &Path, digest: &str) -> Result<Option<EvidenceRecord>, NodError> {
        Ok(self.0.lock().evidence.get(digest).cloned())
    }
    async fn remove(&self, _repo: &Path, digest: &str) -> Result<(), NodError> {
        self.0.lock().evidence.remove(digest);
        Ok(())
    }
    async fn latest(&self, _repo: &Path) -> Result<Option<EvidenceRecord>, NodError> {
        Ok(self
            .0
            .lock()
            .evidence
            .values()
            .max_by(|a, b| {
                a.created
                    .cmp(&b.created)
                    .then_with(|| a.proposal_digest.cmp(&b.proposal_digest))
            })
            .cloned())
    }
}

struct FakeSurface(Shared);
impl FakeSurface {
    fn observation(
        &self,
        path: &OptionPath,
        base_view: bool,
        rev: &str,
        system: &str,
    ) -> ObservationSummary {
        let state = self.0.lock();
        let value = if path.display_dotted() == "list" {
            json!(["base"])
        } else if path.display_dotted() == "attrs" {
            json!({"base": "0"})
        } else {
            json!(true)
        };
        let mut definitions = vec![Definition::new(
            Some("hand.nix".into()),
            None,
            Some(100),
            DefinitionOwner::Hand,
            true,
            Some(ValueRepr::json(value.clone())),
        )];
        if !base_view {
            for doc in state.current_set.iter().map(|(_, doc)| doc) {
                if doc.scope.systems.iter().any(|name| name == system)
                    && doc.path.as_ref() == Some(path)
                {
                    if let Some(value) = doc.value.as_ref() {
                        definitions.push(Definition::new(
                            Some(format!("nod/intents/{}", doc.id.file_name())),
                            None,
                            Some(100),
                            DefinitionOwner::Nod,
                            true,
                            Some(ValueRepr::json(value.data().clone())),
                        ));
                    }
                }
            }
        }
        let _ = rev;
        ObservationSummary {
            defined: true,
            value: ValueRepr::json(value),
            definitions,
            effective_priority: Some(100),
            origin_status: OriginStatus::available(false),
        }
    }

    fn closure(
        &self,
        rev: &str,
        system: &str,
        include_assertions: bool,
    ) -> SystemClosureObservation {
        let state = self.0.lock();
        let (drv, assertions) = state
            .closures
            .get(&(rev.to_string(), system.to_string()))
            .cloned()
            .unwrap_or_else(|| (Some(format!("/nix/store/{system}.drv")), Vec::new()));
        SystemClosureObservation {
            present: true,
            drv_path: drv,
            failed_assertions: if include_assertions {
                assertions
            } else {
                Vec::new()
            },
            warnings: Vec::new(),
            evaluation_failed: false,
        }
    }
}

#[async_trait]
impl SurfaceAdapterPort for FakeSurface {
    fn surface_id(&self) -> &str {
        "nixos"
    }
    fn capabilities(&self) -> SurfaceCapabilities {
        SurfaceCapabilities {
            base_view: true,
            structural_marker: true,
            per_instance_origin: false,
            structured_types: true,
            hidden_systems: false,
        }
    }
    async fn eval_environment(&self, _: &SourceState) -> Result<EvalEnvironment, NodError> {
        Ok(EvalEnvironment::default())
    }
    async fn discover_systems(
        &self,
        _: &SourceState,
        _: &EvalEnvironment,
    ) -> Result<Vec<SystemRef>, NodError> {
        Ok(self
            .0
            .lock()
            .systems
            .iter()
            .map(|name| SystemRef {
                surface_id: "nixos".into(),
                name: name.clone(),
                closure_attr: format!("nixosConfigurations.{name}.config.system.build.toplevel"),
            })
            .collect())
    }
    async fn query(
        &self,
        source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
        _: &EvalEnvironment,
        _: bool,
    ) -> Result<Observation, NodError> {
        self.answer(false, source, system, query)
    }
    async fn query_base_view(
        &self,
        source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
        _: &EvalEnvironment,
        _: bool,
    ) -> Result<Observation, NodError> {
        self.answer(true, source, system, query)
    }
    fn render(&self, intent_set: &IntentSet, system: &str) -> String {
        format!("{system}: {} intents\n", intent_set.len())
    }
    fn render_frozen(&self, intent_set: &IntentSet, systems: &[String]) -> String {
        let mut names = systems.to_vec();
        names.sort();
        names.dedup();
        format!(
            "# nod frozen module v1 (generated by node config freeze)\n# systems: {}\n# intents: {}\n",
            names.join(","),
            intent_set.len()
        )
    }
    fn canonical_loader_bytes(&self) -> Option<&'static str> {
        Some("canonical loader v2\n")
    }
    fn anchor_guidance(&self, system: &SystemRef) -> String {
        format!("anchor guidance for {}", system.name)
    }
    fn reserved_prefixes(&self) -> Vec<Vec<String>> {
        vec![vec!["nod".into(), "intents".into()]]
    }
    fn selector_label_prefixes(&self) -> Vec<Vec<String>> {
        vec![
            vec!["nod".into(), "tags".into()],
            vec!["nod".into(), "roles".into()],
            vec!["nod".into(), "node".into(), "roles".into()],
        ]
    }
    fn loader_file_detection(&self, _: &SourceState) -> LoaderFileDetection {
        self.0.lock().loader.clone()
    }
}

impl FakeSurface {
    fn answer(
        &self,
        base_view: bool,
        source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
    ) -> Result<Observation, NodError> {
        let rev = source.snapshot.revision.clone();
        match query {
            SurfaceQuery::LoaderInfo => {
                let state = self.0.lock();
                let (present, version, system_name, digest, digest_matches) = match &state.loader {
                    LoaderFileDetection::Canonical { version, digest } => (
                        state.anchors,
                        state.anchors.then(|| version.clone()),
                        state.anchors.then(|| {
                            state
                                .anchor_system
                                .get(&system.name)
                                .cloned()
                                .unwrap_or_else(|| system.name.clone())
                        }),
                        Some(digest.clone()),
                        state.anchors,
                    ),
                    LoaderFileDetection::Modified { digest } => {
                        (false, None, None, Some(digest.clone()), false)
                    }
                    LoaderFileDetection::Frozen { digest } => {
                        (false, None, None, Some(digest.clone()), false)
                    }
                    LoaderFileDetection::Missing | LoaderFileDetection::Unknown => {
                        (false, None, None, None, false)
                    }
                };
                let applied = if present && !base_view {
                    expected_markers(&state.current_set, &system.name)
                } else {
                    Vec::new()
                };
                Ok(Observation::LoaderInfo(LoaderInfoObservation {
                    present,
                    version,
                    system: system_name,
                    enabled: Some(present && !base_view),
                    applied,
                    digest,
                    digest_matches,
                }))
            }
            SurfaceQuery::Marker => {
                let state = self.0.lock();
                let present =
                    state.anchors && matches!(state.loader, LoaderFileDetection::Canonical { .. });
                let ids = if present && !base_view {
                    state
                        .marker_override
                        .clone()
                        .unwrap_or_else(|| expected_markers(&state.current_set, &system.name))
                } else {
                    Vec::new()
                };
                Ok(Observation::Marker(MarkerObservation { present, ids }))
            }
            SurfaceQuery::SystemClosure { include_assertions } => Ok(Observation::Closure(
                self.closure(&rev, &system.name, *include_assertions),
            )),
            SurfaceQuery::Admissibility { path, .. } => {
                if let Some(error) = self.0.lock().admissibility_error.clone() {
                    return Err(error);
                }
                let collection = if path.display_dotted() == "list" {
                    nod_domain::config_intent::Collection::List
                } else if path.display_dotted() == "attrs" {
                    nod_domain::config_intent::Collection::Attrs
                } else {
                    nod_domain::config_intent::Collection::None
                };
                Ok(Observation::Admissibility(AdmissibilityObservation {
                    declared: true,
                    collection,
                    type_accepts: true,
                    base_priority: Some(100),
                    blocking_files: vec!["hand.nix".into()],
                    declared_in: None,
                    declaration_files: Vec::new(),
                }))
            }
            SurfaceQuery::Option { path, .. } => Ok(Observation::Option {
                descriptor: Some(OptionDescriptor {
                    type_name: if path.display_dotted() == "list" {
                        "listOf str".into()
                    } else if path.display_dotted() == "attrs" {
                        "attrsOf str".into()
                    } else {
                        "bool".into()
                    },
                    structured: true,
                    read_only: false,
                    merge_strategy: "nixos".into(),
                    destructive: false,
                    privileged: false,
                    value_paths_allowed: false,
                    description: None,
                    declared_in: None,
                    declaration_files: Vec::new(),
                }),
                observation: self.observation(path, base_view, &rev, &system.name),
                raw: None,
            }),
            SurfaceQuery::OptionInventory { under, .. } => Ok(Observation::Inventory {
                paths: under
                    .iter()
                    .map(|_| OptionPath::new(vec!["opt".into()]).unwrap())
                    .collect(),
                descriptors: Vec::new(),
                raw: None,
            }),
            SurfaceQuery::Value { path, .. } => Ok(Observation::Value {
                observation: self.observation(&path.option, base_view, &rev, &system.name),
                raw: None,
            }),
            SurfaceQuery::ModuleGraph { modules } => {
                let state = self.0.lock();
                if let Some(error) = state.module_graph_error.clone() {
                    return Err(error);
                }
                Ok(Observation::ModuleGraph(ModuleGraphObservation {
                    entries: modules
                        .iter()
                        .map(|module| ModuleGraphEntry {
                            module: module.clone(),
                            key: format!("{}:{}", module.kind.as_str(), module.path),
                            present: state.module_graph_present,
                            disabled: state.module_graph_present && !base_view,
                            files: state.module_files.clone(),
                            files_truncated: false,
                        })
                        .collect(),
                }))
            }
            SurfaceQuery::OptionPaths => {
                let state = self.0.lock();
                let configured = if base_view {
                    state.option_paths_v.clone()
                } else {
                    state.option_paths_q.clone()
                };
                Ok(Observation::OptionPaths {
                    paths: configured
                        .unwrap_or_else(|| vec![OptionPath::new(vec!["opt".into()]).unwrap()]),
                    raw: None,
                })
            }
            SurfaceQuery::PackageValue { .. } => {
                let state = self.0.lock();
                let configured = if base_view {
                    state.package_v.clone()
                } else {
                    state.package_q.clone()
                };
                Ok(Observation::PackageValue(configured.unwrap_or(
                    PackageValueObservation {
                        present: false,
                        is_list: false,
                        drv_paths: Vec::new(),
                        expected_drv_paths: Vec::new(),
                        expected_is_list: false,
                        expected_error: None,
                    },
                )))
            }
            SurfaceQuery::DefinitionIndex { .. }
            | SurfaceQuery::OptionValues { .. }
            | SurfaceQuery::RepoOptionIndex => Err(NodError::config_layer(
                "config.query_unsupported",
                "fake surface does not implement CFG-4d queries",
            )),
        }
    }
}

fn make_context(
    shared: &Shared,
    features: FeatureSet,
    policy: Option<PolicySet>,
) -> OperationsContext {
    make_context_at(shared, features, policy, "/tmp/fake-existing-repo")
}

fn make_context_at(
    shared: &Shared,
    features: FeatureSet,
    policy: Option<PolicySet>,
    repo: &str,
) -> OperationsContext {
    let surface: Arc<dyn SurfaceAdapterPort> = Arc::new(FakeSurface(shared.clone()));
    let service = ConfigLayerService::new(
        Arc::new(FakeSource(shared.clone())),
        vec![surface],
        "nod/intents",
        EvalLimits::default(),
    )
    .with_intent_repo(Arc::new(FakeRepo(shared.clone())))
    .with_evidence_store(Arc::new(FakeEvidence(shared.clone())))
    .with_redaction_rules(nod_domain::config_layer::RedactionRules::default());
    let app = AppContext::new(
        Arc::new(NoEvaluator),
        Arc::new(NoDeployer),
        Arc::new(NoDeployer),
    )
    .with_features(features)
    .with_config_layer(Arc::new(service));
    let app = match policy {
        Some(policy) => app.with_policy(Some(Arc::new(policy))),
        None => app,
    };
    OperationsContext::new(Arc::new(app), repo)
}

fn set_input(path: &[&str], systems: &[&str], dry_run: bool) -> ConfigProposeInput {
    ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op: ProposeOp::Set,
            path: path.iter().map(|s| s.to_string()).collect(),
            value: Some(json!({ "kind": "literal", "data": true })),
            systems: systems.iter().map(|s| s.to_string()).collect(),
            id: None,
            order: None,
            selector: None,
            module: None,
            elements: None,
            keys: None,
            freeze: false,
            confirm_fallout: false,
        }],
        reason: "proposal test".into(),
        dry_run,
        surface: None,
        undo: None,
        refresh: Vec::new(),

        brings: false,
        compare_alternatives: false,
    }
}

#[tokio::test]
async fn feature_gate_and_policy_precede_any_operation() {
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::none(), None);
    for error in [
        config_init(&ctx, ConfigInitInput::default())
            .await
            .unwrap_err(),
        config_commit(&ctx, ConfigCommitInput::default())
            .await
            .unwrap_err(),
        config_freeze(
            &ctx,
            ConfigFreezeInput {
                reason: "why".into(),
                dry_run: false,
            },
        )
        .await
        .unwrap_err(),
        config_export(&ctx, ConfigExportInput::default())
            .await
            .unwrap_err(),
    ] {
        assert_eq!(error.body.code, "config.feature_disabled");
        assert_eq!(error.exit_code(), 2);
    }
    assert_eq!(shared.lock().lock_calls, 0);

    for (policy_text, expected) in [
        ("version = 1\ndefault = \"deny\"\n", "policy.denied"),
        (
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"a\"\nactors = [\"*\"]\ncapabilities = [\"config_init\"]\neffect = \"require_approval\"\n",
            "policy.approval_required",
        ),
    ] {
        let policy = PolicySet::from_document(PolicyDocument::from_toml_str(policy_text).unwrap());
        for shared in [Shared(Arc::new(Mutex::new(State::new())))] {
            let ctx = make_context(
                &shared,
                FeatureSet::with_config_layer(),
                Some(policy.clone()),
            );
            let error = config_init(&ctx, ConfigInitInput::default()).await.unwrap_err();
            assert_eq!(error.body.code, expected);
            assert_eq!(error.exit_code(), 3);
            assert_eq!(shared.lock().lock_calls, 0);
        }
    }
}

#[tokio::test]
async fn init_scaffold_kept_dry_run_no_change_refusals_and_source_coupling() {
    // Kept scaffold with source coupling warning (P vs Q drv changed, non-blocking).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.anchors = false;
        state.loader = LoaderFileDetection::Missing;
        state.mutation.change_closure = vec!["alpha".into(), "beta".into()];
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_init(&ctx, ConfigInitInput::default()).await.unwrap();
    assert_eq!(result.report.outcome, InitOutcome::Kept);
    assert!(result.report.gate.satisfied);
    assert_eq!(result.report.guidance.len(), 2);
    assert!(result
        .report
        .warnings
        .iter()
        .any(|w| w.code == "source_coupling"));
    assert_eq!(shared.lock().write_paths_calls, 1);
    assert!(matches!(
        shared.lock().loader,
        LoaderFileDetection::Canonical { .. }
    ));

    // Idempotent no_change when canonical loader is already present.
    let shared_nc = Shared(Arc::new(Mutex::new(State::new())));
    let ctx_nc = make_context(&shared_nc, FeatureSet::with_config_layer(), None);
    let result = config_init(&ctx_nc, ConfigInitInput::default())
        .await
        .unwrap();
    assert_eq!(result.report.outcome, InitOutcome::NoChange);
    assert_eq!(shared_nc.lock().write_paths_calls, 0);

    // Dry-run restores.
    let shared_dr = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared_dr.lock();
        state.anchors = false;
        state.loader = LoaderFileDetection::Missing;
    }
    let ctx_dr = make_context(&shared_dr, FeatureSet::with_config_layer(), None);
    let result = config_init(
        &ctx_dr,
        ConfigInitInput {
            verify: false,
            base: None,
            dry_run: true,
            upgrade: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(result.report.outcome, InitOutcome::DryRun);
    assert_eq!(shared_dr.lock().restore_calls, 1);
    assert!(matches!(
        shared_dr.lock().loader,
        LoaderFileDetection::Missing
    ));

    // Modified loader refusal.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().loader = LoaderFileDetection::Modified { digest: "x".into() };
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_init(&ctx, ConfigInitInput::default())
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.loader_unrecognized");
    assert_eq!(error.exit_code(), 3);

    // Frozen loader refusal.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().loader = LoaderFileDetection::Frozen { digest: "f".into() };
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_init(&ctx, ConfigInitInput::default())
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.layout_frozen");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_paths_calls, 0);

    // Gate failure on new failed assertion reverts.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.anchors = false;
        state.loader = LoaderFileDetection::Missing;
        state
            .mutation
            .add_assertions
            .insert("alpha".into(), vec!["boom".into()]);
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_init(&ctx, ConfigInitInput::default()).await.unwrap();
    assert_eq!(result.report.outcome, InitOutcome::Reverted);
    assert!(!result.report.gate.satisfied);
    assert!(result
        .report
        .gate
        .blocking
        .iter()
        .any(|f| f.code == "assertion_failed"));
    assert_eq!(shared.lock().restore_calls, 1);
    assert!(matches!(shared.lock().loader, LoaderFileDetection::Missing));
}

#[tokio::test]
async fn init_verify_reports_coverage_inert_and_anchor_edit_warning() {
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_init(
        &ctx,
        ConfigInitInput {
            verify: true,
            base: None,
            dry_run: false,
            upgrade: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(result.report.outcome, InitOutcome::Verified);
    assert!(result.report.gate.satisfied);
    assert_eq!(result.report.systems.len(), 2);
    assert!(result.report.systems.iter().all(|s| s.inert));
    assert_eq!(shared.lock().write_paths_calls, 0);

    // Base differs from candidate: warning, still verified (inert proof holds).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().closures.insert(
        ("base".into(), "alpha".into()),
        (Some("/nix/store/alpha-base.drv".into()), Vec::new()),
    );
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_init(
        &ctx,
        ConfigInitInput {
            verify: true,
            base: Some("base".into()),
            dry_run: false,
            upgrade: false,
        },
    )
    .await
    .unwrap();
    assert!(result
        .report
        .warnings
        .iter()
        .any(|w| w.code == "anchor_edit_changed_closure"));
    let alpha = result
        .report
        .systems
        .iter()
        .find(|s| s.system == "alpha")
        .unwrap();
    assert!(alpha.source_coupling);
    assert!(alpha
        .warnings
        .iter()
        .any(|w| w.code == "anchor_edit_changed_closure"));

    // Missing anchor fails verify.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().anchors = false;
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_init(
        &ctx,
        ConfigInitInput {
            verify: true,
            base: None,
            dry_run: false,
            upgrade: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(result.report.outcome, InitOutcome::Failed);
    assert!(!result.report.gate.satisfied);
    assert!(result
        .report
        .anchors
        .iter()
        .all(|a| a.state.token() == "missing"));
}

#[tokio::test]
async fn propose_coverage_evidence_committability_and_frozen_refusal() {
    // Coverage incomplete refuses before write.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().anchors = false;
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(&ctx, set_input(&["opt"], &["alpha"], false))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.anchor_incomplete");
    assert_eq!(error.exit_code(), 3);
    assert!(error.body.details.is_some());
    assert_eq!(shared.lock().write_calls, 0);

    // Kept clean proposal records evidence and is committable.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_propose(&ctx, set_input(&["opt"], &["alpha"], false))
        .await
        .unwrap();
    assert_eq!(
        result.report.outcome,
        nod_domain::config_intent::ProposeOutcome::Kept
    );
    assert!(result.report.evidence.recorded);
    assert!(result.report.evidence.committable);
    assert!(result.report.evidence.reason.is_none());
    assert_eq!(shared.lock().evidence_puts, 1);
    assert!(result.report.undo_of.is_none());

    // Dirty P is not committable and writes no evidence record.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().dirty = true;
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_propose(&ctx, set_input(&["opt"], &["alpha"], false))
        .await
        .unwrap();
    assert_eq!(
        result.report.outcome,
        nod_domain::config_intent::ProposeOutcome::Kept
    );
    assert!(!result.report.evidence.recorded);
    assert!(!result.report.evidence.committable);
    assert_eq!(
        result.report.evidence.reason.as_deref(),
        Some("worktree_dirty_outside_touched")
    );
    assert_eq!(shared.lock().evidence_puts, 0);

    // Frozen layout refuses writes.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().loader = LoaderFileDetection::Frozen { digest: "f".into() };
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(&ctx, set_input(&["opt"], &["alpha"], false))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.layout_frozen");
    assert_eq!(shared.lock().write_calls, 0);
}

#[tokio::test]
async fn propose_undo_path_and_conflict() {
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let parent_doc = document("set-opt", &["opt"], json!(true), &["alpha"]);
    let child_doc = document("set-opt", &["opt"], json!(false), &["alpha"]);
    {
        let mut state = shared.lock();
        state.current_set.set_document(child_doc.clone());
        state.undo_diff = Some(CommitIntentDiff {
            commit: "c0ffee".into(),
            parent: "head-commit".into(),
            before: {
                let mut set = IntentSet::new();
                set.set_document(parent_doc.clone());
                set
            },
            after: {
                let mut set = IntentSet::new();
                set.set_document(child_doc.clone());
                set
            },
            touched_paths: vec!["nod/intents/set-opt.json".into()],
        });
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let input = ConfigProposeInput {
        changes: Vec::new(),
        reason: "undo it".into(),
        dry_run: false,
        surface: None,
        undo: Some(nod_application::operations::config::UndoInput {
            commit: "c0ffee".into(),
        }),
        refresh: Vec::new(),

        brings: false,
        compare_alternatives: false,
    };
    let result = config_propose(&ctx, input).await.unwrap();
    assert_eq!(result.report.undo_of.as_deref(), Some("c0ffee"));
    assert_eq!(
        result.report.outcome,
        nod_domain::config_intent::ProposeOutcome::Kept
    );
    assert_eq!(
        shared
            .lock()
            .current_set
            .get(&parent_doc.id)
            .unwrap()
            .value
            .as_ref()
            .unwrap()
            .data(),
        &json!(true)
    );
    let record = shared
        .lock()
        .evidence
        .values()
        .next()
        .cloned()
        .expect("evidence record");
    assert_eq!(record.operation, "undo");
    assert_eq!(record.reverts, vec!["c0ffee".to_string()]);

    // Current state differs from commit post-state -> undo_conflict.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let other = document("set-opt", &["opt"], json!("drift"), &["alpha"]);
    {
        let mut state = shared.lock();
        state.current_set.set_document(other);
        state.undo_diff = Some(CommitIntentDiff {
            commit: "c0ffee".into(),
            parent: "head-commit".into(),
            before: {
                let mut set = IntentSet::new();
                set.set_document(parent_doc);
                set
            },
            after: {
                let mut set = IntentSet::new();
                set.set_document(child_doc);
                set
            },
            touched_paths: vec!["nod/intents/set-opt.json".into()],
        });
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(
        &ctx,
        ConfigProposeInput {
            changes: Vec::new(),
            reason: "undo".into(),
            dry_run: false,
            surface: None,
            undo: Some(nod_application::operations::config::UndoInput {
                commit: "c0ffee".into(),
            }),
            refresh: Vec::new(),

            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.undo_conflict");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_calls, 0);
}

#[tokio::test]
async fn commit_evidence_binding_recovery_branch_and_reprove() {
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.evidence.insert(
            "a".repeat(64),
            evidence_record(
                &"a".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("a".repeat(64)),
            branch: None,
            message: Some("apply intent".into()),
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(result.report.branch.as_deref(), Some("main"));
    assert!(!result.report.branch_created);
    assert!(result.report.restored);
    assert!(!result.report.recovered);
    assert_eq!(result.report.operation, "propose");
    assert!(result.report.message.contains("Nod-Proposal-Digest: "));
    assert_eq!(shared.lock().commit_calls, 1);
    assert!(shared.lock().evidence.is_empty());
    assert_eq!(
        shared.lock().restored_paths,
        vec!["nod/intents/set-opt.json".to_string()]
    );

    // head_moved.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.evidence.insert(
            "b".repeat(64),
            evidence_record(
                &"b".repeat(64),
                "old-head",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("b".repeat(64)),
            branch: None,
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.head_moved");
    assert_eq!(error.exit_code(), 4);

    // tree mismatch (index tree differs).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.index_tree_value = "other-tree".into();
        state.evidence.insert(
            "c".repeat(64),
            evidence_record(
                &"c".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(PolicySet::from_document(
            PolicyDocument::from_toml_str("version = 1\ndefault = \"allow\"\n").unwrap(),
        )),
    );
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("c".repeat(64)),
            branch: None,
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.commit_tree_mismatch");
    assert_eq!(shared.lock().commit_calls, 0);

    // evidence_missing hint --reprove.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_commit(&ctx, ConfigCommitInput::default())
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.evidence_missing");
    assert_eq!(error.exit_code(), 3);
    assert!(error
        .body
        .hint
        .as_deref()
        .unwrap_or("")
        .contains("--reprove"));

    // Branch mode + crash recovery + branch_exists.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.evidence.insert(
            "d".repeat(64),
            evidence_record(
                &"d".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("d".repeat(64)),
            branch: Some("".into()),
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert!(result.report.branch_created);
    let branch = result.report.branch.clone().unwrap();
    assert!(branch.starts_with("nod/"));
    // Re-run after simulated crash: evidence still present, branch exists with proven tree/parent.
    let shared_recover = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared_recover.lock();
        state.evidence.insert(
            "d".repeat(64),
            evidence_record(
                &"d".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
        state.branch_tips.insert(
            format!("refs/heads/{branch}"),
            RevInfo {
                commit: "prior-crash-commit".into(),
                tree: "proven-tree".into(),
                parents: vec!["head-commit".into()],
            },
        );
    }
    let ctx_recover = make_context(&shared_recover, FeatureSet::with_config_layer(), None);
    let recovered = config_commit(
        &ctx_recover,
        ConfigCommitInput {
            proposal_digest: Some("d".repeat(64)),
            branch: Some(branch.clone()),
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert!(recovered.report.recovered);
    assert!(recovered.report.restored);
    assert_eq!(recovered.report.commit, "prior-crash-commit");

    // Secret-looking message refused before commit.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.evidence.insert(
            "e".repeat(64),
            evidence_record(
                &"e".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("e".repeat(64)),
            branch: None,
            message: Some("token=ghp_1234567890abcdefghijklmnopqrstuvwxyz".into()),
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.secret_value_refused");
    assert_eq!(shared.lock().commit_calls, 0);

    // Reprove path from hand-edited intent (no evidence record).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state
            .current_set
            .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
        state.dirty = true;
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: None,
            branch: None,
            message: Some("hand edit".into()),
            reprove: true,
            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        result.report.touched_paths,
        vec!["nod/intents/set-opt.json"]
    );
    assert!(shared.lock().commit_calls >= 1);
}

#[tokio::test]
async fn freeze_equivalence_gate_revert_and_export_read_only() {
    // Successful freeze: frozen module written, intents deleted, dry-run restores,
    // loader detected frozen and writes refused.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state
            .current_set
            .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_freeze(
        &ctx,
        ConfigFreezeInput {
            reason: "freeze it".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        result.report.outcome,
        nod_domain::config_intent::ProposeOutcome::Kept
    );
    assert!(result.report.gate.satisfied);
    assert!(matches!(
        shared.lock().loader,
        LoaderFileDetection::Frozen { .. }
    ));
    assert!(shared.lock().current_set.is_empty());
    // Subsequent write operation refuses layout_frozen.
    let error = config_freeze(
        &ctx,
        ConfigFreezeInput {
            reason: "again".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.layout_frozen");

    // Dry-run restores.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared
        .lock()
        .current_set
        .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_freeze(
        &ctx,
        ConfigFreezeInput {
            reason: "dry".into(),
            dry_run: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        result.report.outcome,
        nod_domain::config_intent::ProposeOutcome::DryRun
    );
    assert_eq!(shared.lock().restore_calls, 1);
    assert!(matches!(
        shared.lock().loader,
        LoaderFileDetection::Canonical { .. }
    ));
    assert!(!shared.lock().current_set.is_empty());

    // Mismatch on a system without intents reverts and adds source_coupling_suspected.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state
            .current_set
            .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
        state.mutation.change_closure = vec!["beta".into()];
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_freeze(
        &ctx,
        ConfigFreezeInput {
            reason: "mismatch".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        result.report.outcome,
        nod_domain::config_intent::ProposeOutcome::Reverted
    );
    assert!(!result.report.gate.satisfied);
    assert!(result
        .report
        .gate
        .blocking
        .iter()
        .any(|f| f.code == "freeze_drv_mismatch"));
    assert!(result
        .report
        .gate
        .blocking
        .iter()
        .any(|f| f.code == "source_coupling_suspected"));
    assert_eq!(shared.lock().restore_calls, 1);

    // Export: same bytes as frozen renderer, read-only, refusals.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared
        .lock()
        .current_set
        .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let result = config_export(&ctx, ConfigExportInput::default())
        .await
        .unwrap();
    assert!(result.report.nix.starts_with("# nod frozen module v1"));
    assert_eq!(result.report.systems, vec!["alpha", "beta"]);
    assert!(!result.report.redacted);
    assert_eq!(shared.lock().write_paths_calls, 0);
    // Single-system export.
    let single = config_export(
        &ctx,
        ConfigExportInput {
            system: Some("alpha".into()),
            out: None,
            force: false,
            intents: Vec::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(single.report.systems, vec!["alpha"]);
    // Refuse path under nod/.
    let error = config_export(
        &ctx,
        ConfigExportInput {
            system: None,
            out: Some("nod/export.nix".into()),
            force: false,
            intents: Vec::new(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.reserved_path");
    assert_eq!(error.exit_code(), 3);
    // Existing output file needs --force.
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("export.nix");
    std::fs::write(&out, "old\n").unwrap();
    let error = config_export(
        &ctx,
        ConfigExportInput {
            system: None,
            out: Some(out.display().to_string()),
            force: false,
            intents: Vec::new(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.exit_code(), 2);
    let ok = config_export(
        &ctx,
        ConfigExportInput {
            system: None,
            out: Some(out.display().to_string()),
            force: true,
            intents: Vec::new(),
        },
    )
    .await
    .unwrap();
    assert!(ok.report.out.is_some());
    assert_eq!(std::fs::read_to_string(&out).unwrap(), ok.report.nix);
}

#[tokio::test]
async fn init_refuses_non_intent_entries_and_freeze_requires_complete_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("nod/intents")).unwrap();
    std::fs::write(repo.join("nod/intents/notes.txt"), "not an intent").unwrap();
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.anchors = false;
        state.loader = LoaderFileDetection::Missing;
    }
    let ctx = make_context_at(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        repo.to_str().unwrap(),
    );
    let error = config_init(&ctx, ConfigInitInput::default())
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.layout_unsupported");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_paths_calls, 0);

    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().anchors = false;
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_freeze(
        &ctx,
        ConfigFreezeInput {
            reason: "freeze".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.anchor_incomplete");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_paths_calls, 0);
}

#[tokio::test]
async fn commit_remaining_refusals_and_undo_unsupported() {
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.branch = None;
        state.evidence.insert(
            "f".repeat(64),
            evidence_record(
                &"f".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("f".repeat(64)),
            branch: None,
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.head_detached");
    assert_eq!(error.exit_code(), 3);

    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.branch_tips.insert(
            "refs/heads/feature".into(),
            RevInfo {
                commit: "other".into(),
                tree: "other-tree".into(),
                parents: vec!["head-commit".into()],
            },
        );
        state.evidence.insert(
            "1".repeat(64),
            evidence_record(
                &"1".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("1".repeat(64)),
            branch: Some("feature".into()),
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.branch_exists");
    assert_eq!(error.exit_code(), 3);

    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("2".repeat(64)),
            branch: Some("-bad".into()),
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.branch_invalid");
    assert_eq!(error.exit_code(), 2);

    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.tracked_clean = false;
        state.evidence.insert(
            "3".repeat(64),
            evidence_record(
                &"3".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("3".repeat(64)),
            branch: None,
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.commit_tree_mismatch");
    assert_eq!(shared.lock().commit_calls, 0);

    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.head_commit = "post-crash-commit".into();
        state.head_tree = "proven-tree".into();
        state.head_parents = vec!["head-commit".into()];
        state.evidence.insert(
            "4".repeat(64),
            evidence_record(
                &"4".repeat(64),
                "head-commit",
                "proven-tree",
                &["nod/intents/set-opt.json"],
            ),
        );
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let recovered = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some("4".repeat(64)),
            branch: None,
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert!(recovered.report.recovered);
    assert_eq!(recovered.report.commit, "post-crash-commit");
    assert_eq!(recovered.report.branch.as_deref(), Some("main"));
    assert_eq!(shared.lock().commit_calls, 0);

    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(
        &ctx,
        ConfigProposeInput {
            changes: Vec::new(),
            reason: "undo".into(),
            dry_run: false,
            surface: None,
            undo: Some(nod_application::operations::config::UndoInput {
                commit: "missing".into(),
            }),
            refresh: Vec::new(),

            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.undo_unsupported");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_calls, 0);
}

fn change_input(change: ProposeChangeInput, reason: &str) -> ConfigProposeInput {
    ConfigProposeInput {
        changes: vec![change],
        reason: reason.into(),
        dry_run: false,
        surface: None,
        undo: None,
        refresh: Vec::new(),

        brings: false,
        compare_alternatives: false,
    }
}

fn exclude_change(module: &str, modules_path: bool, systems: &[&str]) -> ProposeChangeInput {
    ProposeChangeInput {
        op: ProposeOp::ExcludeModule,
        path: Vec::new(),
        value: None,
        systems: systems.iter().map(|s| s.to_string()).collect(),
        id: None,
        order: None,
        selector: None,
        module: Some(nod_domain::config_intent::ModuleRef {
            kind: if modules_path {
                nod_domain::config_intent::ModuleKind::ModulesPath
            } else {
                nod_domain::config_intent::ModuleKind::RepoPath
            },
            path: module.into(),
        }),
        elements: None,
        keys: None,
        freeze: false,
        confirm_fallout: false,
    }
}

#[tokio::test]
async fn v2_exclusion_loader_gate_fallout_and_module_graph_refusals() {
    // Loader v1 refuses v2 writes before locking.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().loader = LoaderFileDetection::Canonical {
        version: "1".into(),
        digest: "loader-digest".into(),
    };
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(
        &ctx,
        change_input(
            exclude_change("modules/top.nix", false, &["alpha"]),
            "exclude",
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.loader_upgrade_required");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().write_calls, 0);

    // Untracked repo_path is refused before write.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().path_tracked = false;
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(
        &ctx,
        change_input(
            exclude_change("modules/top.nix", false, &["alpha"]),
            "exclude",
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.module_not_imported");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_calls, 0);

    // Missing module graph maps to module_graph_unavailable.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().module_graph_error = Some(NodError::config_layer(
        "config.query_unsupported",
        "graph unavailable",
    ));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(
        &ctx,
        change_input(
            exclude_change("modules/top.nix", false, &["alpha"]),
            "exclude",
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.module_graph_unavailable");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_calls, 0);

    // Module not imported in the base view is refused before write.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().module_graph_present = false;
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(
        &ctx,
        change_input(
            exclude_change("modules/top.nix", false, &["alpha"]),
            "exclude",
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.module_not_imported");
    assert_eq!(shared.lock().write_calls, 0);

    // Fallout requires confirmation; unconfirmed proposal reverts and reports it.
    let setup_fallout = |shared: &Shared| {
        let mut state = shared.lock();
        state.module_files = vec![
            "modules/nested.nix".into(),
            "modules/nested/inner.nix".into(),
        ];
        state.option_paths_q = Some(vec![OptionPath::new(vec!["opt".into()]).unwrap()]);
        state.option_paths_v = Some(vec![
            OptionPath::new(vec!["opt".into()]).unwrap(),
            OptionPath::new(vec!["opt".into(), "removed".into()]).unwrap(),
        ]);
    };
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    setup_fallout(&shared);
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let report = config_propose(
        &ctx,
        change_input(
            exclude_change("modules/nested.nix", false, &["alpha"]),
            "exclude",
        ),
    )
    .await
    .unwrap()
    .report;
    assert_eq!(report.outcome, ProposeOutcome::Reverted);
    assert!(!report.gate.satisfied);
    assert!(report
        .gate
        .blocking
        .iter()
        .any(|failure| failure.code == "fallout_unconfirmed"));
    assert_eq!(report.fallout.len(), 1);
    assert_eq!(report.fallout[0].removed_modules.len(), 2);
    assert_eq!(report.fallout[0].removed_options_count, 1);
    assert_eq!(
        report.fallout[0].removed_options,
        vec![OptionPath::new(vec!["opt".into(), "removed".into()]).unwrap()]
    );
    assert_eq!(shared.lock().restore_calls, 1);

    let shared = Shared(Arc::new(Mutex::new(State::new())));
    setup_fallout(&shared);
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let mut change = exclude_change("modules/nested.nix", false, &["alpha"]);
    change.confirm_fallout = true;
    let report = config_propose(&ctx, change_input(change, "exclude confirmed"))
        .await
        .unwrap()
        .report;
    assert_eq!(report.outcome, ProposeOutcome::Kept, "{:?}", report.gate);
    assert!(report.gate.satisfied);
    assert_eq!(report.fallout.len(), 1);
    let marker = expected_markers(&shared.lock().current_set, "alpha");
    assert_eq!(marker.len(), 1);
    assert!(marker[0].starts_with("exclude-module-modules-nested-"));
}

#[tokio::test]
async fn v2_snapshot_override_remove_selectors_and_refresh() {
    // Override on a List collection requires freeze acknowledgment.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_propose(
        &ctx,
        change_input(
            ProposeChangeInput {
                op: ProposeOp::Override,
                path: vec!["list".into()],
                value: Some(json!({"kind":"literal","data":["x"]})),
                systems: vec!["alpha".into()],
                id: None,
                order: None,
                selector: None,
                module: None,
                elements: None,
                keys: None,
                freeze: false,
                confirm_fallout: false,
            },
            "override list",
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.freeze_ack_required");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_calls, 0);

    // With --freeze the use case computes the base digest and stores v2.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let report = config_propose(
        &ctx,
        change_input(
            ProposeChangeInput {
                op: ProposeOp::Override,
                path: vec!["list".into()],
                value: Some(json!({"kind":"literal","data":["x"]})),
                systems: vec!["alpha".into()],
                id: None,
                order: None,
                selector: None,
                module: None,
                elements: None,
                keys: None,
                freeze: true,
                confirm_fallout: false,
            },
            "override list",
        ),
    )
    .await
    .unwrap()
    .report;
    assert_eq!(report.outcome, ProposeOutcome::Kept, "{:?}", report.gate);
    let stored_doc = shared
        .lock()
        .current_set
        .iter()
        .map(|(_, doc)| doc.clone())
        .next()
        .unwrap();
    assert_eq!(stored_doc.schema_version, 2);
    let freeze = stored_doc.freeze.clone().unwrap();
    assert_eq!(freeze.base_digest, base_digest(&json!(["base"])));
    assert!(freeze.removed.is_none());

    // Remove computes base minus removed and stores an override with freeze.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let report = config_propose(
        &ctx,
        change_input(
            ProposeChangeInput {
                op: ProposeOp::Remove,
                path: vec!["list".into()],
                value: None,
                systems: vec!["alpha".into()],
                id: None,
                order: None,
                selector: None,
                module: None,
                elements: Some(vec![json!("base")]),
                keys: None,
                freeze: true,
                confirm_fallout: false,
            },
            "remove base",
        ),
    )
    .await
    .unwrap()
    .report;
    assert_eq!(report.outcome, ProposeOutcome::Kept, "{:?}", report.gate);
    let stored_doc = shared
        .lock()
        .current_set
        .iter()
        .map(|(_, doc)| doc.clone())
        .next()
        .unwrap();
    assert_eq!(stored_doc.op, IntentOp::Override);
    assert_eq!(stored_doc.value.as_ref().unwrap().data(), &json!([]));
    assert_eq!(
        stored_doc.freeze.as_ref().unwrap().removed,
        Some(vec![json!("base")])
    );

    // Selector resolves against host inventory (tag edge -> alpha).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let report = config_propose(
        &ctx,
        change_input(
            ProposeChangeInput {
                op: ProposeOp::Set,
                path: vec!["opt".into()],
                value: Some(json!({"kind":"literal","data":true})),
                systems: Vec::new(),
                id: Some("set-tagged".into()),
                order: None,
                selector: Some(nod_domain::config_intent::Selector::tag("edge")),
                module: None,
                elements: None,
                keys: None,
                freeze: false,
                confirm_fallout: false,
            },
            "tag selector",
        ),
    )
    .await
    .unwrap()
    .report;
    assert_eq!(report.outcome, ProposeOutcome::Kept, "{:?}", report.gate);
    let stored_doc = shared
        .lock()
        .current_set
        .get(&IntentId::parse("set-tagged").unwrap())
        .cloned()
        .unwrap();
    assert_eq!(stored_doc.scope.systems, vec!["alpha".to_string()]);
    assert_eq!(
        stored_doc.scope.selector,
        Some(nod_domain::config_intent::Selector::tag("edge"))
    );
    assert_eq!(stored_doc.schema_version, 2);
    assert_eq!(report.selector_resolutions.len(), 1);
    assert_eq!(report.selector_resolutions[0].systems, vec!["alpha"]);

    // Empty selector result is typed.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let mut change = ProposeChangeInput {
        op: ProposeOp::Set,
        path: vec!["opt".into()],
        value: Some(json!({"kind":"literal","data":true})),
        systems: Vec::new(),
        id: None,
        order: None,
        selector: Some(nod_domain::config_intent::Selector::tag("missing")),
        module: None,
        elements: None,
        keys: None,
        freeze: false,
        confirm_fallout: false,
    };
    let _ = &mut change;
    let error = config_propose(&ctx, change_input(change, "empty selector"))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.selector_empty");
    assert_eq!(error.exit_code(), 2);

    // Circular selector label writes are refused.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let selector_change = ProposeChangeInput {
        op: ProposeOp::Set,
        path: vec!["opt".into()],
        value: Some(json!({"kind":"literal","data":true})),
        systems: Vec::new(),
        id: Some("set-selector".into()),
        order: None,
        selector: Some(nod_domain::config_intent::Selector::tag("edge")),
        module: None,
        elements: None,
        keys: None,
        freeze: false,
        confirm_fallout: false,
    };
    let circular_change = ProposeChangeInput {
        op: ProposeOp::Set,
        path: vec!["nod".into(), "roles".into()],
        value: Some(json!({"kind":"literal","data":"x"})),
        systems: vec!["alpha".into()],
        id: None,
        order: None,
        selector: None,
        module: None,
        elements: None,
        keys: None,
        freeze: false,
        confirm_fallout: false,
    };
    let input = ConfigProposeInput {
        changes: vec![selector_change, circular_change],
        reason: "circular".into(),
        dry_run: false,
        surface: None,
        undo: None,
        refresh: Vec::new(),

        brings: false,
        compare_alternatives: false,
    };
    let error = config_propose(&ctx, input).await.unwrap_err();
    assert_eq!(error.body.code, "config.selector_circular");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_calls, 0);

    // Refresh recomputes a stale remove snapshot and refreshes a selector.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        let mut snapshot = document("override-list", &["list"], json!(["stale"]), &["alpha"]);
        snapshot.schema_version = 2;
        snapshot.op = IntentOp::Override;
        snapshot.freeze = Some(nod_domain::config_intent::Freeze {
            base_digest: "0".repeat(64),
            removed: Some(vec![json!("base")]),
        });
        state.current_set.set_document(snapshot);
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let mut input = ConfigProposeInput {
        changes: Vec::new(),
        reason: "refresh snapshot".into(),
        dry_run: false,
        surface: None,
        undo: None,
        refresh: vec!["override-list".into()],

        brings: false,
        compare_alternatives: false,
    };
    let report = config_propose(&ctx, input.clone()).await.unwrap().report;
    assert_eq!(report.outcome, ProposeOutcome::Kept, "{:?}", report.gate);
    let refreshed = shared
        .lock()
        .current_set
        .get(&IntentId::parse("override-list").unwrap())
        .cloned()
        .unwrap();
    assert_eq!(refreshed.value.as_ref().unwrap().data(), &json!([]));
    assert_eq!(
        refreshed.freeze.as_ref().unwrap().base_digest,
        base_digest(&json!(["base"]))
    );

    // Refresh not applicable for a plain set intent.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().current_set.set_document(document(
        "set-plain",
        &["opt"],
        json!(false),
        &["alpha"],
    ));
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    input.refresh = vec!["set-plain".into()];
    let error = config_propose(&ctx, input).await.unwrap_err();
    assert_eq!(error.body.code, "config.refresh_not_applicable");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(shared.lock().write_calls, 0);
}

#[tokio::test]
async fn init_upgrade_equivalence_refusals_and_plain_v1_hint() {
    // Plain init on canonical v1 reports no_change with upgrade hint.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().loader = LoaderFileDetection::Canonical {
        version: "1".into(),
        digest: "loader-digest".into(),
    };
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let report = config_init(&ctx, ConfigInitInput::default())
        .await
        .unwrap()
        .report;
    assert_eq!(report.outcome, InitOutcome::NoChange);
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.code == "loader_upgrade_available"));

    // Upgrade on v1 writes only loader v2 and passes equivalence.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().loader = LoaderFileDetection::Canonical {
        version: "1".into(),
        digest: "loader-digest".into(),
    };
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let report = config_init(
        &ctx,
        ConfigInitInput {
            upgrade: true,
            ..ConfigInitInput::default()
        },
    )
    .await
    .unwrap()
    .report;
    assert_eq!(report.outcome, InitOutcome::Kept, "{:?}", report.gate);
    assert!(report.gate.satisfied);
    assert_eq!(shared.lock().write_paths_calls, 1);
    assert!(matches!(
        shared.lock().loader,
        LoaderFileDetection::Canonical { ref version, .. } if version == "2"
    ));
    assert_eq!(shared.lock().restored_paths.len(), 0);

    // Already v2 upgrade is no_change.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().loader = LoaderFileDetection::Canonical {
        version: "2".into(),
        digest: "loader-digest".into(),
    };
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let report = config_init(
        &ctx,
        ConfigInitInput {
            upgrade: true,
            ..ConfigInitInput::default()
        },
    )
    .await
    .unwrap()
    .report;
    assert_eq!(report.outcome, InitOutcome::NoChange);
    assert!(!report
        .warnings
        .iter()
        .any(|warning| warning.code == "loader_upgrade_available"));
    assert_eq!(shared.lock().write_paths_calls, 0);

    // DrvPath mismatch reverts the upgrade and reports both codes.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        state.loader = LoaderFileDetection::Canonical {
            version: "1".into(),
            digest: "loader-digest".into(),
        };
        state.mutation.change_closure = vec!["alpha".into()];
    }
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let report = config_init(
        &ctx,
        ConfigInitInput {
            upgrade: true,
            ..ConfigInitInput::default()
        },
    )
    .await
    .unwrap()
    .report;
    assert_eq!(report.outcome, InitOutcome::Reverted);
    assert!(!report.gate.satisfied);
    assert!(report
        .gate
        .blocking
        .iter()
        .any(|failure| failure.code == "upgrade_drv_mismatch"));
    assert!(report
        .gate
        .blocking
        .iter()
        .any(|failure| failure.code == "source_coupling_suspected"));
    assert_eq!(shared.lock().restore_calls, 1);
    assert!(matches!(
        shared.lock().loader,
        LoaderFileDetection::Canonical { ref version, .. } if version == "1"
    ));

    // Modified loader and verify+upgrade exclusivity are refused.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared.lock().loader = LoaderFileDetection::Modified { digest: "m".into() };
    let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
    let error = config_init(
        &ctx,
        ConfigInitInput {
            upgrade: true,
            ..ConfigInitInput::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.loader_unrecognized");
    assert_eq!(error.exit_code(), 3);
    let error = config_init(
        &ctx,
        ConfigInitInput {
            verify: true,
            upgrade: true,
            ..ConfigInitInput::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.intent_invalid");
    assert_eq!(error.exit_code(), 2);
}

#[tokio::test]
async fn cfg5a_freeze_and_handover_authorize_policy_v2_subject_before_write() {
    let v2 = |body: &str| PolicySet::from_document(PolicyDocument::from_toml_str(body).unwrap());
    // Freeze allow on the stored intent path.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared
        .lock()
        .current_set
        .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"allow-opt\"\nactors = [\"*\"]\ncapabilities = [\"config_freeze\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\nscope = { tags = [\"edge\"] }\n",
        )),
    );
    let result = config_freeze(
        &ctx,
        ConfigFreezeInput {
            reason: "freeze it".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(result.report.outcome, ProposeOutcome::Kept);
    assert_eq!(shared.lock().write_paths_calls, 1);

    // Freeze deny on the intent path fails before lock/write.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared
        .lock()
        .current_set
        .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2(
            "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"deny-opt\"\nactors = [\"*\"]\ncapabilities = [\"config_freeze\"]\neffect = \"deny\"\noption_paths = [\"opt\"]\n",
        )),
    );
    let error = config_freeze(
        &ctx,
        ConfigFreezeInput {
            reason: "freeze it".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.denied");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().write_paths_calls, 0);

    // Freeze require_approval refuses (non-commit config operations consume
    // no approval) before lock/write.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared
        .lock()
        .current_set
        .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2(
            "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_freeze\"]\neffect = \"require_approval\"\noption_paths = [\"opt\"]\n",
        )),
    );
    let error = config_freeze(
        &ctx,
        ConfigFreezeInput {
            reason: "freeze it".into(),
            dry_run: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.approval_required");
    assert_eq!(shared.lock().lock_calls, 0);

    // Handover deny on the named intent path fails before lock/write.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared
        .lock()
        .current_set
        .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2(
            "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"deny-opt\"\nactors = [\"*\"]\ncapabilities = [\"config_handover\"]\neffect = \"deny\"\noption_paths = [\"opt\"]\n",
        )),
    );
    let error = config_handover(
        &ctx,
        ConfigHandoverInput {
            kind: HandoverKind::Detach,
            intents: vec!["set-opt".into()],
            patch: None,
            reason: "detach it".into(),
            dry_run: false,
            commit: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.denied");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().write_paths_calls, 0);

    // Handover allow reaches the use case; policy does not deny it.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    shared
        .lock()
        .current_set
        .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"allow-opt\"\nactors = [\"*\"]\ncapabilities = [\"config_handover\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\nscope = { tags = [\"edge\"] }\n",
        )),
    );
    let outcome = config_handover(
        &ctx,
        ConfigHandoverInput {
            kind: HandoverKind::Detach,
            intents: vec!["set-opt".into()],
            patch: None,
            reason: "detach it".into(),
            dry_run: true,
            commit: false,
        },
    )
    .await;
    if let Err(error) = outcome {
        assert!(
            !error.body.code.starts_with("policy."),
            "policy allow must pass authorization: {}",
            error.body.code
        );
    }
    assert_eq!(shared.lock().lock_calls, 1);
}

struct MemoryApprovals {
    approvals: Mutex<Vec<Approval>>,
}

impl MemoryApprovals {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            approvals: Mutex::new(Vec::new()),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn seed(
        &self,
        capability: &str,
        plan_hash: Option<&str>,
        created_by: Actor,
        created_at: Timestamp,
        expires_at: Timestamp,
        used_at: Option<Timestamp>,
    ) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        self.approvals.lock().unwrap().push(Approval {
            id,
            capability: capability.to_string(),
            plan_hash: plan_hash.map(str::to_string),
            created_by,
            created_at,
            expires_at,
            used_at,
        });
        id
    }

    fn get(&self, id: uuid::Uuid) -> Option<Approval> {
        self.approvals
            .lock()
            .unwrap()
            .iter()
            .find(|approval| approval.id == id)
            .cloned()
    }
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
            .find(|approval| approval.id == check.approval_id)
            .ok_or_else(|| ApprovalError::NotFound(check.approval_id.to_string()))?;
        validate_approval(approval, &check)?;
        approval.used_at = Some(check.now);
        Ok(approval.clone())
    }

    async fn list(&self) -> Result<Vec<Approval>, NodError> {
        Ok(self.approvals.lock().unwrap().clone())
    }
}

fn test_actor(uid: u32, user: &str) -> Actor {
    Actor {
        uid,
        user: user.to_string(),
        groups: Vec::new(),
        agent: None,
    }
}

struct MemoryAudit {
    entries: Mutex<Vec<AuditEntry>>,
    fail: Mutex<bool>,
}

impl MemoryAudit {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(Vec::new()),
            fail: Mutex::new(false),
        })
    }

    fn failing() -> Arc<Self> {
        let audit = Self::new();
        *audit.fail.lock().unwrap() = true;
        audit
    }

    fn recorded(&self) -> Vec<AuditEntry> {
        self.entries.lock().unwrap().clone()
    }
}

#[async_trait]
impl AuditStorePort for MemoryAudit {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        if *self.fail.lock().unwrap() {
            return Err(NodError::unavailable("audit write failed"));
        }
        self.entries.lock().unwrap().push(entry);
        Ok(())
    }

    async fn entries(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        let mut entries = self.entries.lock().unwrap().clone();
        if let Some(host) = host {
            entries.retain(|entry| entry.host == host);
        }
        entries.reverse();
        if let Some(limit) = limit {
            entries.truncate(limit);
        }
        Ok(entries)
    }
}

fn make_governed_context(
    shared: &Shared,
    policy: PolicySet,
    actor: Actor,
    approvals: Option<Arc<dyn ApprovalStorePort>>,
    audit: Option<Arc<dyn AuditStorePort>>,
) -> OperationsContext {
    let ctx = make_context(shared, FeatureSet::with_config_layer(), Some(policy)).with_actor(actor);
    let ctx = match approvals {
        Some(approvals) => ctx.with_approvals(Some(approvals)),
        None => ctx,
    };
    match audit {
        Some(audit) => ctx.with_audit_store(Some(audit)),
        None => ctx,
    }
}

fn seed_commit_evidence(
    shared: &Shared,
    proposal_digest: &str,
    systems: &[&str],
) -> EvidenceRecord {
    let mut state = shared.lock();
    let doc = document("set-opt", &["opt"], json!(true), systems);
    state.current_set.set_document(doc);
    let digest = intent_set_digest(&state.current_set);
    let mut record = evidence_record(
        proposal_digest,
        "head-commit",
        "proven-tree",
        &["nod/intents/set-opt.json"],
    );
    record.intent_set_digest = digest;
    state
        .evidence
        .insert(proposal_digest.to_string(), record.clone());
    record
}

fn commit_input(digest: &str, approval_id: Option<uuid::Uuid>) -> ConfigCommitInput {
    ConfigCommitInput {
        proposal_digest: Some(digest.to_string()),
        branch: None,
        message: None,
        reprove: false,
        approval_id: approval_id.map(|id| id.to_string()),
    }
}

fn v2_policy(body: &str) -> PolicySet {
    PolicySet::from_document(PolicyDocument::from_toml_str(body).unwrap())
}

fn closed_window_day() -> &'static str {
    let tomorrow = chrono::Utc::now().date_naive() + chrono::Duration::days(1);
    match chrono::Datelike::weekday(&tomorrow) {
        chrono::Weekday::Mon => "Mon",
        chrono::Weekday::Tue => "Tue",
        chrono::Weekday::Wed => "Wed",
        chrono::Weekday::Thu => "Thu",
        chrono::Weekday::Fri => "Fri",
        chrono::Weekday::Sat => "Sat",
        chrono::Weekday::Sun => "Sun",
    }
}

#[tokio::test]
async fn cfg5a_commit_policy_v2_subject_allow_deny_window_max_hosts_and_mismatch() {
    let requester = test_actor(1000, "alice");
    let digest = "a".repeat(64);

    // Allow on the touched intent path/systems (inventory tags/roles).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"allow-opt\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\nscope = { tags = [\"edge\"] }\n",
        ),
        requester.clone(),
        None,
        None,
    );
    let result = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap();
    assert_eq!(result.report.commit, "commit");
    assert_eq!(shared.lock().commit_calls, 1);
    assert!(shared.lock().evidence.is_empty());

    // Explicit deny rule matches any overlapping path; reason includes rule id.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"deny-opt\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"deny\"\noption_paths = [\"opt\"]\n",
        ),
        requester.clone(),
        None,
        None,
    );
    let error = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "policy.denied");
    assert!(error.body.message.contains("deny-opt"));
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);

    // Closed window.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let day = closed_window_day();
    let ctx = make_governed_context(
        &shared,
        v2_policy(&format!(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"window\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\nwindows = [{{ days = [\"{day}\"], start = \"00:00\", end = \"23:59\", timezone = \"UTC\" }}]\n"
        )),
        requester.clone(),
        None,
        None,
    );
    let error = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "policy.window_closed");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);

    // max_hosts counts subject systems.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha", "beta"]);
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"one\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\nmax_hosts = 1\n",
        ),
        requester.clone(),
        None,
        None,
    );
    let error = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "policy.max_hosts");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);

    // Evidence digest mismatch fails closed before policy/commit.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let mut record = seed_commit_evidence(&shared, &digest, &["alpha"]);
    record.intent_set_digest = "wrong-digest".into();
    shared.lock().evidence.insert(digest.clone(), record);
    let ctx = make_governed_context(
        &shared,
        v2_policy("version = 2\ndefault = \"allow\"\n"),
        requester.clone(),
        None,
        None,
    );
    let error = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.evidence_mismatch");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);

    // Intents unreadable for the subject fails closed.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    shared.lock().read_intents_error = Some(NodError::config_layer(
        "config.repository_unsupported",
        "intents unreadable",
    ));
    let ctx = make_governed_context(
        &shared,
        v2_policy("version = 2\ndefault = \"allow\"\n"),
        requester.clone(),
        None,
        None,
    );
    let error = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.policy_subject_unavailable");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);

    // Feature gate before policy.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::none(),
        Some(v2_policy("version = 2\ndefault = \"deny\"\n")),
    )
    .with_actor(requester.clone());
    let error = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.feature_disabled");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(shared.lock().lock_calls, 0);
}

#[tokio::test]
async fn cfg5a_commit_approvals_bind_proposal_digest_and_refuse_agents() {
    let requester = test_actor(1000, "alice");
    let approver = test_actor(1001, "bob");
    let digest = "a".repeat(64);
    let other_digest = "b".repeat(64);
    let require_policy = v2_policy(
        "version = 2\ndefault = \"deny\"\napprovers = [\"user:bob\", \"user:alice\"]\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\noption_paths = [\"opt\"]\n",
    );
    let base_time = now();
    let approval_deadline = base_time + chrono::Duration::seconds(900);

    // Missing approval refuses with a hint and no commit.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let approvals = MemoryApprovals::new();
    let ctx = make_governed_context(
        &shared,
        require_policy.clone(),
        requester.clone(),
        Some(approvals.clone()),
        None,
    );
    let error = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "policy.approval_required");
    assert!(error
        .body
        .hint
        .as_deref()
        .unwrap_or("")
        .contains("config commit --approval"));
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);

    // Valid approval bound to the proposal digest succeeds and is consumed.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let approvals = MemoryApprovals::new();
    let approval_id = approvals.seed(
        "config_commit",
        Some(&digest),
        approver.clone(),
        base_time,
        approval_deadline,
        None,
    );
    let ctx = make_governed_context(
        &shared,
        require_policy.clone(),
        requester.clone(),
        Some(approvals.clone()),
        None,
    );
    let result = config_commit(&ctx, commit_input(&digest, Some(approval_id)))
        .await
        .unwrap();
    assert_eq!(result.report.commit, "commit");
    assert!(approvals.get(approval_id).unwrap().used_at.is_some());
    assert_eq!(shared.lock().commit_calls, 1);

    // Failure matrix: each invalid approval refuses without commit.
    type ApprovalSeed = Box<dyn Fn(&MemoryApprovals) -> uuid::Uuid>;
    let cases: Vec<(&str, ApprovalSeed)> = vec![
        ("used", {
            let digest = digest.clone();
            let approver = approver.clone();
            Box::new(move |store| {
                store.seed(
                    "config_commit",
                    Some(&digest),
                    approver.clone(),
                    base_time,
                    approval_deadline,
                    Some(base_time),
                )
            })
        }),
        ("expired", {
            let digest = digest.clone();
            let approver = approver.clone();
            Box::new(move |store| {
                store.seed(
                    "config_commit",
                    Some(&digest),
                    approver.clone(),
                    base_time - chrono::Duration::seconds(2000),
                    base_time - chrono::Duration::seconds(1000),
                    None,
                )
            })
        }),
        ("capability_mismatch", {
            let digest = digest.clone();
            let approver = approver.clone();
            Box::new(move |store| {
                store.seed(
                    "deploy_apply",
                    Some(&digest),
                    approver.clone(),
                    base_time,
                    approval_deadline,
                    None,
                )
            })
        }),
        ("plan_mismatch", {
            let other_digest = other_digest.clone();
            let approver = approver.clone();
            Box::new(move |store| {
                store.seed(
                    "config_commit",
                    Some(&other_digest),
                    approver.clone(),
                    base_time,
                    approval_deadline,
                    None,
                )
            })
        }),
        ("not_approver", {
            let digest = digest.clone();
            Box::new(move |store| {
                store.seed(
                    "config_commit",
                    Some(&digest),
                    test_actor(1002, "mallory"),
                    base_time,
                    approval_deadline,
                    None,
                )
            })
        }),
        ("self_approval", {
            let digest = digest.clone();
            let requester = requester.clone();
            Box::new(move |store| {
                store.seed(
                    "config_commit",
                    Some(&digest),
                    requester.clone(),
                    base_time,
                    approval_deadline,
                    None,
                )
            })
        }),
        ("agent_not_allowed", {
            let digest = digest.clone();
            let approver = approver.clone();
            Box::new(move |store| {
                let mut agent = approver.clone();
                agent.agent = Some("ci".into());
                store.seed(
                    "config_commit",
                    Some(&digest),
                    agent,
                    base_time,
                    approval_deadline,
                    None,
                )
            })
        }),
    ];
    for (reason, seed) in cases {
        let shared = Shared(Arc::new(Mutex::new(State::new())));
        seed_commit_evidence(&shared, &digest, &["alpha"]);
        let approvals = MemoryApprovals::new();
        let approval_id = seed(&approvals);
        let ctx = make_governed_context(
            &shared,
            require_policy.clone(),
            requester.clone(),
            Some(approvals),
            None,
        );
        let error = config_commit(&ctx, commit_input(&digest, Some(approval_id)))
            .await
            .unwrap_err();
        assert_eq!(
            error.body.code, "policy.approval_invalid",
            "reason {reason}"
        );
        assert_eq!(
            error
                .body
                .details
                .as_ref()
                .and_then(|details| details.get("reason"))
                .and_then(|value| value.as_str()),
            Some(reason),
            "reason {reason}"
        );
        assert_eq!(error.exit_code(), 3);
        assert_eq!(shared.lock().lock_calls, 0, "reason {reason}");
        assert_eq!(shared.lock().commit_calls, 0, "reason {reason}");
    }

    // require_plan with an omitted digest refuses plan.required (no fallback
    // to the latest evidence record's digest).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"plan\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\nrequire_plan = true\n",
        ),
        requester.clone(),
        None,
        None,
    );
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: None,
            branch: None,
            message: None,
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "plan.required");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);

    // v1 require_approval commit is satisfiable with a matching approval (A5).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let approvals = MemoryApprovals::new();
    let approval_id = approvals.seed(
        "config_commit",
        Some(&digest),
        approver.clone(),
        base_time,
        approval_deadline,
        None,
    );
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 1\ndefault = \"deny\"\napprovers = [\"user:bob\"]\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\n",
        ),
        requester.clone(),
        Some(approvals),
        None,
    );
    let result = config_commit(&ctx, commit_input(&digest, Some(approval_id)))
        .await
        .unwrap();
    assert_eq!(result.report.commit, "commit");
    assert_eq!(shared.lock().commit_calls, 1);

    // v1 missing approval keeps the same code (`policy.approval_required`).
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 1\ndefault = \"deny\"\napprovers = [\"user:bob\"]\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\n",
        ),
        requester,
        Some(MemoryApprovals::new()),
        None,
    );
    let error = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "policy.approval_required");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);
}

#[tokio::test]
async fn cfg5a_commit_audit_under_policy_v2_records_committed_failed_and_warning() {
    let requester = test_actor(1000, "alice");
    let approver = test_actor(1001, "bob");
    let digest = "a".repeat(64);
    let allow_policy = v2_policy(
        "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"allow-opt\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\n",
    );

    // One signed audit entry after a successful v2 commit; detail bounded and
    // canonical JSON with subjects and digests.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let audit = MemoryAudit::new();
    let ctx = make_governed_context(
        &shared,
        allow_policy.clone(),
        requester.clone(),
        None,
        Some(audit.clone()),
    );
    let result = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap();
    assert!(result.report.warnings.is_empty());
    let entries = audit.recorded();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.operation.as_str(), "config");
    assert_eq!(entry.outcome, "committed");
    assert_eq!(entry.host, "local");
    assert_eq!(entry.capability.as_deref(), Some("config_commit"));
    assert_eq!(entry.revision.as_deref(), Some("commit"));
    assert_eq!(entry.actor.as_ref(), Some(&requester));
    let detail = entry.detail.as_deref().unwrap();
    assert!(detail.len() <= 4096);
    let parsed: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(parsed["proposal_digest"], digest);
    assert_eq!(parsed["surface"], "nixos");
    assert_eq!(parsed["systems"], serde_json::json!(["alpha"]));
    assert_eq!(parsed["paths"], serde_json::json!(["opt"]));
    assert_eq!(parsed["truncated"], false);
    // Canonical JSON is sorted and compact.
    assert_eq!(
        detail.as_bytes().to_vec(),
        nod_domain::canonical::canonical_json(&parsed).unwrap()
    );

    // v1 policy commits record no audit entry and no warning.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let audit = MemoryAudit::new();
    let ctx = make_governed_context(
        &shared,
        v2_policy("version = 1\ndefault = \"allow\"\n"),
        requester.clone(),
        None,
        Some(audit.clone()),
    );
    let result = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap();
    assert!(result.report.warnings.is_empty());
    assert!(audit.recorded().is_empty());

    // A failing audit write does not roll back the commit and reports the
    // additive warning on the receipt.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let ctx = make_governed_context(
        &shared,
        allow_policy.clone(),
        requester.clone(),
        None,
        Some(MemoryAudit::failing()),
    );
    let result = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap();
    assert_eq!(result.report.commit, "commit");
    assert!(result
        .report
        .warnings
        .contains(&"config.audit_unavailable".to_string()));
    assert_eq!(shared.lock().commit_calls, 1);
    assert!(shared.lock().evidence.is_empty());

    // Missing audit store is reported as unavailable too.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    let ctx = make_governed_context(&shared, allow_policy.clone(), requester.clone(), None, None);
    let result = config_commit(&ctx, commit_input(&digest, None))
        .await
        .unwrap();
    assert!(result
        .report
        .warnings
        .contains(&"config.audit_unavailable".to_string()));

    // Approval consumed but commit failed records one `failed` entry.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    seed_commit_evidence(&shared, &digest, &["alpha"]);
    shared.lock().commit_error = Some(NodError::config_layer(
        "config.commit_failed",
        "commit failed",
    ));
    let approvals = MemoryApprovals::new();
    let approval_id = approvals.seed(
        "config_commit",
        Some(&digest),
        approver,
        now(),
        now() + chrono::Duration::seconds(900),
        None,
    );
    let audit = MemoryAudit::new();
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"deny\"\napprovers = [\"user:bob\"]\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\noption_paths = [\"opt\"]\n",
        ),
        requester,
        Some(approvals),
        Some(audit.clone()),
    );
    let error = config_commit(&ctx, commit_input(&digest, Some(approval_id)))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.commit_failed");
    let entries = audit.recorded();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].outcome, "failed");
    assert_eq!(entries[0].capability.as_deref(), Some("config_commit"));
    let expected_approval_id = approval_id.to_string();
    assert_eq!(
        entries[0].approval_id.as_deref(),
        Some(expected_approval_id.as_str())
    );
    assert_eq!(entries[0].operation.as_str(), "config");
    assert_eq!(entries[0].revision.as_deref(), None);
}

#[tokio::test]
async fn cfg5a_reprove_binds_approval_to_fresh_digest_and_handover_commit_hint() {
    let requester = test_actor(1000, "alice");
    let approver = test_actor(1001, "bob");
    let reprove_state = || {
        let shared = Shared(Arc::new(Mutex::new(State::new())));
        {
            let mut state = shared.lock();
            state
                .current_set
                .set_document(document("set-opt", &["opt"], json!(true), &["alpha"]));
            state.dirty = true;
        }
        shared
    };
    let allow_v2 = v2_policy("version = 2\ndefault = \"allow\"\n");

    // First reprove (allow) computes the fresh digest.
    let shared = reprove_state();
    let ctx = make_governed_context(
        &shared,
        allow_v2,
        requester.clone(),
        None,
        Some(MemoryAudit::new()),
    );
    let first = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: None,
            branch: None,
            message: None,
            reprove: true,
            approval_id: None,
        },
    )
    .await
    .unwrap();
    let fresh_digest = first.report.proposal_digest.clone();
    assert_eq!(fresh_digest.len(), 64);

    // Reproving with an approval bound to that fresh digest succeeds.
    let shared = reprove_state();
    let approvals = MemoryApprovals::new();
    let approval_id = approvals.seed(
        "config_commit",
        Some(&fresh_digest),
        approver.clone(),
        now(),
        now() + chrono::Duration::seconds(900),
        None,
    );
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"deny\"\napprovers = [\"user:bob\"]\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\noption_paths = [\"opt\"]\n",
        ),
        requester.clone(),
        Some(approvals.clone()),
        Some(MemoryAudit::new()),
    );
    let result = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: None,
            branch: None,
            message: None,
            reprove: true,
            approval_id: Some(approval_id.to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(result.report.proposal_digest, fresh_digest);
    assert!(approvals.get(approval_id).unwrap().used_at.is_some());

    // An approval for another digest is refused with plan_mismatch and no
    // commit; the staged writes are restored.
    let shared = reprove_state();
    let approvals = MemoryApprovals::new();
    let approval_id = approvals.seed(
        "config_commit",
        Some(&"b".repeat(64)),
        approver,
        now(),
        now() + chrono::Duration::seconds(900),
        None,
    );
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"deny\"\napprovers = [\"user:bob\"]\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\noption_paths = [\"opt\"]\n",
        ),
        requester.clone(),
        Some(approvals),
        Some(MemoryAudit::new()),
    );
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: None,
            branch: None,
            message: None,
            reprove: true,
            approval_id: Some(approval_id.to_string()),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.approval_invalid");
    assert_eq!(
        error
            .body
            .details
            .as_ref()
            .and_then(|details| details.get("reason"))
            .and_then(|value| value.as_str()),
        Some("plan_mismatch")
    );
    assert_eq!(shared.lock().commit_calls, 0);
    assert!(shared.lock().restore_calls >= 1);

    // require_plan with an omitted digest refuses before writing.
    let shared = reprove_state();
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"plan\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\nrequire_plan = true\n",
        ),
        requester.clone(),
        None,
        Some(MemoryAudit::new()),
    );
    let error = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: None,
            branch: None,
            message: None,
            reprove: true,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "plan.required");
    assert_eq!(shared.lock().write_paths_calls, 0);
    assert_eq!(shared.lock().commit_calls, 0);

    // config_handover --commit under a require_approval commit rule refuses
    // with a hint to run `config commit --approval` and carries no approval id.
    let shared = Shared(Arc::new(Mutex::new(State::new())));
    {
        let mut state = shared.lock();
        let doc = document("set-opt", &["opt"], json!(true), &["alpha"]);
        state.current_set.set_document(doc.clone());
        state.base_set.set_document(doc);
    }
    let ctx = make_governed_context(
        &shared,
        v2_policy(
            "version = 2\ndefault = \"deny\"\napprovers = [\"user:bob\"]\n[[rules]]\nid = \"handover\"\nactors = [\"*\"]\ncapabilities = [\"config_handover\"]\neffect = \"allow\"\noption_paths = [\"opt\"]\n[[rules]]\nid = \"commit\"\nactors = [\"*\"]\ncapabilities = [\"config_commit\"]\neffect = \"require_approval\"\noption_paths = [\"opt\"]\n",
        ),
        requester,
        None,
        Some(MemoryAudit::new()),
    );
    let error = config_handover(
        &ctx,
        ConfigHandoverInput {
            kind: HandoverKind::Detach,
            intents: vec!["set-opt".into()],
            patch: None,
            reason: "detach".into(),
            dry_run: false,
            commit: true,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.approval_required");
    assert!(error
        .body
        .hint
        .as_deref()
        .unwrap_or("")
        .contains("config commit --approval"));
    assert_eq!(shared.lock().commit_calls, 0);
}

#[tokio::test]
async fn package_value_admission_errors_propagate() {
    for (code, exit) in [
        ("config.package_not_found", 2),
        ("config.package_unavailable", 3),
    ] {
        let shared = Shared(Arc::new(Mutex::new(State::new())));
        shared.lock().admissibility_error = Some(NodError::config_layer(code, "package problem"));
        let ctx = make_context(&shared, FeatureSet::with_config_layer(), None);
        let error = config_propose(
            &ctx,
            change_input(
                ProposeChangeInput {
                    op: ProposeOp::Add,
                    path: vec!["optPkgList".into()],
                    value: Some(json!({
                        "kind": "package",
                        "data": [{"attr": ["hello"]}]
                    })),
                    systems: vec!["alpha".into()],
                    id: None,
                    order: None,
                    selector: None,
                    module: None,
                    elements: None,
                    keys: None,
                    freeze: false,
                    confirm_fallout: false,
                },
                "package admission",
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, code);
        assert_eq!(error.exit_code(), exit);
        assert_eq!(shared.lock().write_calls, 0);
    }
}
