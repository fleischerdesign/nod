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
    config_commit, config_export, config_freeze, config_init, config_propose, ConfigCommitInput,
    ConfigExportInput, ConfigFreezeInput, ConfigInitInput, ConfigProposeInput, ProposeChangeInput,
    ProposeOp,
};
use nod_application::operations::OperationsContext;
use nod_domain::config_intent::{
    expected_markers, AdmissibilityObservation, IntentDocument, IntentId, IntentOp, IntentScope,
    IntentSet, IntentValue, IntentWrite, RestoreReport, WriteReceipt,
};
use nod_domain::config_layer::{
    Definition, DefinitionOwner, EvalEnvironment, EvalLimits, LoaderFileDetection,
    LoaderInfoObservation, MarkerObservation, Observation, ObservationSummary, OptionDescriptor,
    OptionPath, OriginStatus, SourceState, SurfaceCapabilities, SurfaceQuery,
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
use nod_domain::ports::config_layer::{
    EvidenceStorePort, IntentLockGuard, IntentRecord, IntentRepoPort, IntentScan, SourceFetchPort,
    SurfaceAdapterPort,
};
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;

struct NoEvaluator;
#[async_trait]
impl EvaluatorPort for NoEvaluator {
    async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
        Ok(Vec::new())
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
}

impl State {
    fn new() -> Self {
        Self {
            systems: vec!["alpha".into(), "beta".into()],
            anchors: true,
            anchor_system: HashMap::new(),
            marker_override: None,
            loader: LoaderFileDetection::Canonical {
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
        scope: IntentScope {
            systems: systems.iter().map(|s| s.to_string()).collect(),
        },
        path: OptionPath::new(path.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
        op: IntentOp::Set,
        value: IntentValue::literal(data),
        reason: "seed reason".into(),
        actor: "user:test".into(),
        order: None,
        provenance: None,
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
                if doc.scope.systems.iter().any(|name| name == system) && &doc.path == path {
                    definitions.push(Definition::new(
                        Some(format!("nod/intents/{}", doc.id.file_name())),
                        None,
                        Some(100),
                        DefinitionOwner::Nod,
                        true,
                        Some(ValueRepr::json(doc.value.data().clone())),
                    ));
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
        Some("canonical loader v1\n")
    }
    fn anchor_guidance(&self, system: &SystemRef) -> String {
        format!("anchor guidance for {}", system.name)
    }
    fn reserved_prefixes(&self) -> Vec<Vec<String>> {
        vec![vec!["nod".into(), "intents".into()]]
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
                    LoaderFileDetection::Canonical { digest } => (
                        state.anchors,
                        state.anchors.then(|| "1".to_string()),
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
            SurfaceQuery::Admissibility { .. } => {
                Ok(Observation::Admissibility(AdmissibilityObservation {
                    declared: true,
                    collection: nod_domain::config_intent::Collection::None,
                    type_accepts: true,
                    base_priority: Some(100),
                    blocking_files: vec!["hand.nix".into()],
                }))
            }
            SurfaceQuery::Option { path, .. } => Ok(Observation::Option {
                descriptor: Some(OptionDescriptor {
                    type_name: "bool".into(),
                    structured: true,
                    read_only: false,
                    merge_strategy: "nixos".into(),
                    destructive: false,
                    privileged: false,
                    value_paths_allowed: false,
                    description: None,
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
        }],
        reason: "proposal test".into(),
        dry_run,
        surface: None,
        undo: None,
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
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.undo_unsupported");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().write_calls, 0);
}
