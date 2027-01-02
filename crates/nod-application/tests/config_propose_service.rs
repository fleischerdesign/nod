//! CFG-3 `config_propose` application tests with fake source/surface/repo.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use nod_application::config_layer::{ConfigLayerService, FeatureSet};
use nod_application::context::AppContext;
use nod_application::operations::config::{
    config_propose, ConfigProposeInput, ProposeChangeInput, ProposeOp,
};
use nod_application::operations::OperationsContext;
use nod_domain::config_intent::{
    expected_markers, IntentDocument, IntentId, IntentOp, IntentScope, IntentSet, IntentValue,
    IntentWrite, ProposeOutcome, RestoreReport, WriteReceipt,
};
use nod_domain::config_layer::{
    CheckStatus, Definition, DefinitionOwner, EvalEnvironment, EvalLimits, LoaderFileDetection,
    Observation, ObservationSummary, OptionDescriptor, OptionPath, OriginStatus, ProofResult,
    SourceState, SurfaceCapabilities, SurfaceQuery, SystemClosureObservation, SystemRef, ValueRepr,
};
use nod_domain::config_workspace::{EvidenceRecord, HeadRef, RevInfo};
use nod_domain::errors::NodError;
use nod_domain::gitops::SourceSnapshot;
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::ports::config_layer::{
    EvidenceStorePort, IntentLockGuard, IntentRepoPort, SourceFetchPort, SurfaceAdapterPort,
};
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;

struct NoEvaluator;
#[async_trait]
impl EvaluatorPort for NoEvaluator {
    async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
        Ok(vec![
            HostEntity::new("device", "device", true),
            HostEntity::new("sibling", "sibling", true),
        ])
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

struct FakeState {
    systems: Vec<String>,
    revisions: BTreeMap<String, IntentSet>,
    current_rev: String,
    written: bool,
    lock_busy: bool,
    lock_calls: u32,
    preflight_error: Option<NodError>,
    write_error: Option<NodError>,
    restore_error: Option<NodError>,
    concurrent: bool,
    fingerprint_calls: u32,
    write_calls: u32,
    restore_calls: u32,
    loader_detection: LoaderFileDetection,
    system_failures: HashMap<String, Vec<String>>,
    closure_error: Option<NodError>,
    admissibility: HashMap<String, nod_domain::config_intent::AdmissibilityObservation>,
    admissibility_error: Option<NodError>,
    hand_defs: HashMap<(String, String), (Value, i64)>,
    option_override: Option<(String, String, String, ObservationSummary)>,
    evidence: BTreeMap<String, EvidenceRecord>,
    evidence_puts: u32,
    read_intents_error: Option<NodError>,
}

impl FakeState {
    fn new() -> Self {
        Self {
            systems: vec!["device".to_string(), "sibling".to_string()],
            revisions: BTreeMap::from([
                ("P".to_string(), IntentSet::new()),
                ("Q".to_string(), IntentSet::new()),
            ]),
            current_rev: "P".to_string(),
            written: false,
            lock_busy: false,
            lock_calls: 0,
            preflight_error: None,
            write_error: None,
            restore_error: None,
            concurrent: false,
            fingerprint_calls: 0,
            write_calls: 0,
            restore_calls: 0,
            loader_detection: LoaderFileDetection::Canonical {
                version: "1".to_string(),
                digest: "loaderdigest".to_string(),
            },
            system_failures: HashMap::new(),
            closure_error: None,
            admissibility: HashMap::new(),
            admissibility_error: None,
            hand_defs: HashMap::new(),
            option_override: None,
            evidence: BTreeMap::new(),
            evidence_puts: 0,
            read_intents_error: None,
        }
    }
}

#[derive(Clone)]
struct Shared(Arc<Mutex<FakeState>>);

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.0.lock().unwrap()
    }
}

struct FakeSource(Shared);
#[async_trait]
impl SourceFetchPort for FakeSource {
    async fn resolve_revision(&self, _: &Path, _rev: &str) -> Result<String, NodError> {
        Ok("P".to_string())
    }
    async fn source_at_revision(&self, _: &Path, rev: &str) -> Result<SourceState, NodError> {
        Ok(source_state(rev))
    }
    async fn working_tree_source(&self, _: &Path) -> Result<SourceState, NodError> {
        let rev = self.0.lock().current_rev.clone();
        let mut state = source_state(&rev);
        state.dirty = self.0.lock().written;
        Ok(state)
    }
    async fn head_revision(&self, _: &Path) -> Result<Option<String>, NodError> {
        Ok(Some("P".to_string()))
    }
    async fn lock_digest(&self, _: &SourceState) -> Result<String, NodError> {
        Ok("lockdigest".to_string())
    }
    async fn read_intent_set(&self, source: &SourceState) -> Result<IntentSet, NodError> {
        let state = self.0.lock();
        if let Some(error) = state.read_intents_error.clone() {
            return Err(error);
        }
        Ok(state
            .revisions
            .get(&source.snapshot.revision)
            .cloned()
            .unwrap_or_default())
    }
}

fn source_state(rev: &str) -> SourceState {
    let dirty = rev == "Q";
    SourceState {
        snapshot: SourceSnapshot {
            revision: rev.to_string(),
            source_path: PathBuf::from("/tmp/fake-propose"),
            digest: Some(format!("digest-{rev}")),
            pinned: true,
        },
        dirty,
        untracked_count: 0,
        untracked_included: false,
        tree: if dirty {
            None
        } else {
            Some("head-tree".to_string())
        },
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
        Ok(state
            .revisions
            .get(&source.snapshot.revision)
            .cloned()
            .unwrap_or_default())
    }
    async fn preflight(&self, _repo: &Path, _paths: &[String]) -> Result<(), NodError> {
        let error = self.0.lock().preflight_error.clone();
        match error {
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
        let mut set = state.revisions.get("P").cloned().unwrap_or_default();
        for write in writes {
            match &write.document {
                Some(document) => {
                    set.set_document(document.clone());
                }
                None => {
                    set.documents.remove(&write.id);
                }
            }
        }
        state.revisions.insert("Q".to_string(), set);
        state.current_rev = "Q".to_string();
        state.written = true;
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
        if let Some(error) = state.restore_error.clone() {
            return Err(error);
        }
        state.written = false;
        state.current_rev = "P".to_string();
        Ok(RestoreReport::default())
    }
    async fn status_fingerprint(
        &self,
        _repo: &Path,
        _exclude: &[String],
    ) -> Result<String, NodError> {
        let mut state = self.0.lock();
        if !state.concurrent {
            return Ok("fp".to_string());
        }
        state.fingerprint_calls += 1;
        Ok(if state.fingerprint_calls == 1 {
            "fp1".to_string()
        } else {
            "fp2".to_string()
        })
    }
    async fn index_tree(&self, _repo: &Path) -> Result<String, NodError> {
        Ok(if self.0.lock().written {
            "tree-Q".to_string()
        } else {
            "head-tree".to_string()
        })
    }
    async fn head_ref(&self, _repo: &Path) -> Result<HeadRef, NodError> {
        Ok(HeadRef {
            commit: "head-commit".to_string(),
            branch: Some("main".to_string()),
        })
    }
    async fn rev_info(&self, _repo: &Path, rev: &str) -> Result<RevInfo, NodError> {
        if rev == "HEAD" || rev == "head-commit" {
            Ok(RevInfo {
                commit: "head-commit".to_string(),
                tree: "head-tree".to_string(),
                parents: Vec::new(),
            })
        } else {
            Err(NodError::config_layer(
                "config.repository_unsupported",
                "unknown revision",
            ))
        }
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
            .max_by(|left, right| left.created.cmp(&right.created))
            .cloned())
    }
}

struct FakeSurface(Shared);
impl FakeSurface {
    fn option_observation(
        &self,
        rev: &str,
        system: &str,
        path: &OptionPath,
        base_view: bool,
    ) -> ObservationSummary {
        let state = self.0.lock();
        let key = (system.to_string(), path.display_dotted());
        if let Some((ov_rev, ov_system, ov_path, observation)) = &state.option_override {
            if ov_rev == rev && ov_system == system && ov_path == &path.display_dotted() {
                return observation.clone();
            }
        }
        let hand = state.hand_defs.get(&key).cloned();
        let default_value = |path: &str| -> Value {
            match path {
                "list" => json!(["base"]),
                "attrs" => json!({"base": "0"}),
                "scalar" => json!("hand"),
                _ => json!(false),
            }
        };
        let mut definitions = Vec::new();
        let mut value = hand
            .as_ref()
            .map(|(value, _)| value.clone())
            .unwrap_or_else(|| default_value(&path.display_dotted()));
        let mut effective_priority = hand.as_ref().map(|(_, priority)| *priority);
        let mut defined = hand.is_some();
        if let Some((hand_value, priority)) = &hand {
            definitions.push(Definition::new(
                Some("hand.nix".into()),
                None,
                Some(*priority),
                DefinitionOwner::Hand,
                true,
                Some(ValueRepr::json(hand_value.clone())),
            ));
        }
        if !base_view {
            if let Some(set) = state.revisions.get(rev) {
                for document in set.iter().map(|(_, document)| document) {
                    if !document.scope.systems.iter().any(|name| name == system) {
                        continue;
                    }
                    if document.path.as_ref() != Some(path) {
                        continue;
                    }
                    let Some(doc_value) = document.value.as_ref() else {
                        continue;
                    };
                    let data = doc_value.data().clone();
                    let priority = if document.op == IntentOp::Override {
                        50
                    } else {
                        100
                    };
                    match document.op {
                        IntentOp::Set | IntentOp::Override => {
                            value = data.clone();
                            if !definitions.is_empty() {
                                for definition in &mut definitions {
                                    definition.effective = false;
                                }
                            }
                            definitions.push(Definition::new(
                                Some(format!("nod/intents/{}", document.id.file_name())),
                                None,
                                Some(priority),
                                DefinitionOwner::Nod,
                                true,
                                Some(ValueRepr::json(data)),
                            ));
                            effective_priority = Some(priority);
                            defined = true;
                        }
                        IntentOp::Add => {
                            match (&value, &data) {
                                (Value::Array(base), Value::Array(add)) => {
                                    let mut merged = base.clone();
                                    merged.extend(add.clone());
                                    value = Value::Array(merged);
                                }
                                (Value::Object(base), Value::Object(add)) => {
                                    let mut merged = base.clone();
                                    for (key, item) in add {
                                        merged.insert(key.clone(), item.clone());
                                    }
                                    value = Value::Object(merged);
                                }
                                _ => {}
                            }
                            definitions.push(Definition::new(
                                Some(format!("nod/intents/{}", document.id.file_name())),
                                None,
                                Some(priority),
                                DefinitionOwner::Nod,
                                true,
                                Some(ValueRepr::json(data)),
                            ));
                            effective_priority = Some(100);
                            defined = true;
                        }
                        IntentOp::ExcludeModule => {}
                    }
                }
            }
        }
        ObservationSummary {
            defined,
            value: ValueRepr::json(value),
            definitions,
            effective_priority,
            origin_status: OriginStatus::available(false),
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
    fn reserved_prefixes(&self) -> Vec<Vec<String>> {
        vec![vec!["nod".to_string(), "intents".to_string()]]
    }
    fn loader_file_detection(&self, _: &SourceState) -> LoaderFileDetection {
        self.0.lock().loader_detection.clone()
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
            SurfaceQuery::Marker => {
                let state = self.0.lock();
                let ids = if base_view {
                    Vec::new()
                } else {
                    state
                        .revisions
                        .get(&rev)
                        .map(|set| expected_markers(set, &system.name))
                        .unwrap_or_default()
                };
                Ok(Observation::Marker(
                    nod_domain::config_layer::MarkerObservation { present: true, ids },
                ))
            }
            SurfaceQuery::LoaderInfo => {
                let state = self.0.lock();
                let (digest, digest_matches) = match &state.loader_detection {
                    LoaderFileDetection::Canonical { digest, .. } => (Some(digest.clone()), true),
                    LoaderFileDetection::Modified { digest } => (Some(digest.clone()), false),
                    LoaderFileDetection::Frozen { digest } => (Some(digest.clone()), false),
                    LoaderFileDetection::Missing | LoaderFileDetection::Unknown => (None, false),
                };
                let applied = if base_view {
                    Vec::new()
                } else {
                    state
                        .revisions
                        .get(&rev)
                        .map(|set| expected_markers(set, &system.name))
                        .unwrap_or_default()
                };
                Ok(Observation::LoaderInfo(
                    nod_domain::config_layer::LoaderInfoObservation {
                        present: true,
                        version: Some("1".into()),
                        system: Some(system.name.clone()),
                        enabled: Some(!base_view),
                        applied,
                        digest,
                        digest_matches,
                    },
                ))
            }
            SurfaceQuery::Admissibility { path, .. } => {
                let state = self.0.lock();
                if let Some(error) = state.admissibility_error.clone() {
                    return Err(error);
                }
                if let Some(observation) = state.admissibility.get(&path.display_dotted()) {
                    return Ok(Observation::Admissibility(observation.clone()));
                }
                Ok(Observation::Admissibility(
                    nod_domain::config_intent::AdmissibilityObservation {
                        declared: true,
                        collection: nod_domain::config_intent::Collection::None,
                        type_accepts: true,
                        base_priority: Some(100),
                        blocking_files: vec!["hand.nix".into()],
                        declared_in: None,
                        declaration_files: Vec::new(),
                    },
                ))
            }
            SurfaceQuery::SystemClosure { include_assertions } => {
                let state = self.0.lock();
                if let Some(error) = state.closure_error.clone() {
                    return Err(error);
                }
                let failed_assertions = if *include_assertions {
                    state
                        .system_failures
                        .get(&system.name)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                Ok(Observation::Closure(SystemClosureObservation {
                    present: true,
                    drv_path: Some(format!("/nix/store/{}.drv", system.name)),
                    failed_assertions,
                    warnings: Vec::new(),
                    evaluation_failed: false,
                }))
            }
            SurfaceQuery::Option { path, .. } => {
                let observation = self.option_observation(&rev, &system.name, path, base_view);
                Ok(Observation::Option {
                    descriptor: Some(OptionDescriptor {
                        type_name: "bool".into(),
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
                    observation,
                    raw: None,
                })
            }
            SurfaceQuery::OptionInventory { under, .. } => Ok(Observation::Inventory {
                paths: under
                    .iter()
                    .map(|_| OptionPath::new(vec!["a".into(), "b".into()]).unwrap())
                    .collect(),
                descriptors: Vec::new(),
                raw: None,
            }),
            SurfaceQuery::Value { path, .. } => {
                let observation =
                    self.option_observation(&rev, &system.name, &path.option, base_view);
                Ok(Observation::Value {
                    observation,
                    raw: None,
                })
            }
            SurfaceQuery::ModuleGraph { modules } => Ok(Observation::ModuleGraph(
                nod_domain::config_layer::ModuleGraphObservation {
                    entries: modules
                        .iter()
                        .map(|module| nod_domain::config_layer::ModuleGraphEntry {
                            module: module.clone(),
                            key: format!("{}:{}", module.kind.as_str(), module.path),
                            present: true,
                            disabled: !base_view,
                            files: Vec::new(),
                            files_truncated: false,
                        })
                        .collect(),
                },
            )),
            SurfaceQuery::OptionPaths => Ok(Observation::OptionPaths {
                paths: vec![OptionPath::new(vec!["a".into(), "b".into()]).unwrap()],
                raw: None,
            }),
            SurfaceQuery::PackageValue { .. } => Ok(Observation::PackageValue(
                nod_domain::config_layer::PackageValueObservation {
                    present: false,
                    is_list: false,
                    drv_paths: Vec::new(),
                    expected_drv_paths: Vec::new(),
                    expected_is_list: false,
                    expected_error: None,
                },
            )),
            SurfaceQuery::DefinitionIndex { .. }
            | SurfaceQuery::OptionValues { .. }
            | SurfaceQuery::RepoOptionIndex => Err(nod_domain::errors::NodError::config_layer(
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
    intents_dir: &str,
) -> OperationsContext {
    let surface: Arc<dyn SurfaceAdapterPort> = Arc::new(FakeSurface(shared.clone()));
    let service = ConfigLayerService::new(
        Arc::new(FakeSource(shared.clone())),
        vec![surface],
        intents_dir,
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
    OperationsContext::new(Arc::new(app), "/tmp/fake-repo")
}

fn set_input(path: &[&str], data: Value, systems: &[&str], dry_run: bool) -> ConfigProposeInput {
    ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op: ProposeOp::Set,
            path: path.iter().map(|s| s.to_string()).collect(),
            value: Some(json!({ "kind": "literal", "data": data })),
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

fn document(id: &str, path: &[&str], op: IntentOp, data: Value) -> IntentDocument {
    IntentDocument {
        schema_version: 1,
        id: IntentId::parse(id).unwrap(),
        surface: "nixos".into(),
        scope: IntentScope::new(vec!["device".into()]),
        path: Some(
            OptionPath::new(path.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
        ),
        op,
        value: Some(IntentValue::literal(data)),
        reason: "seed intent".into(),
        actor: "user:test".into(),
        order: None,
        provenance: None,
        module: None,
        freeze: None,
    }
}

#[tokio::test]
async fn kept_dry_run_and_no_change_outcomes() {
    // Kept.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let result = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap();
    assert_eq!(result.report.outcome, ProposeOutcome::Kept);
    assert_eq!(result.report.check.status, CheckStatus::Proven);
    assert!(result.report.gate.satisfied);
    assert!(result.report.index.staged);
    assert!(!result.report.index.restored);
    assert!(!result.report.changes.is_empty());
    assert_eq!(result.report.loader.version.as_deref(), Some("1"));
    assert!(result.report.preview.nix.contains("device:"));
    assert_eq!(result.report.proposal_digest.as_str().len(), 64);
    assert_eq!(shared.lock().restore_calls, 0);
    assert_eq!(shared.lock().write_calls, 1);

    // Dry run restores.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let result = config_propose(&ctx, set_input(&["a", "b"], json!(true), &["device"], true))
        .await
        .unwrap();
    assert_eq!(result.report.outcome, ProposeOutcome::DryRun);
    assert!(!result.report.index.staged);
    assert!(result.report.index.restored);
    assert_eq!(shared.lock().restore_calls, 1);
    assert!(!shared.lock().written);

    // Build the deterministic document via a first kept proposal, then repeat.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let first = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap();
    let id = first.report.changes[0].id.clone();
    // Reset state to P with the kept document as base, then repeat.
    {
        let mut state = shared.lock();
        let kept = state.revisions.get("Q").unwrap().clone();
        let mut p = kept.clone();
        let mut doc = p.documents.get(&id).unwrap().clone();
        doc.reason = "proposal test".into();
        p.set_document(doc);
        state.revisions.insert("P".into(), p);
        state.current_rev = "P".into();
        state.written = false;
        state.write_calls = 0;
    }
    let second = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap();
    assert_eq!(second.report.outcome, ProposeOutcome::NoChange);
    assert_eq!(shared.lock().write_calls, 0);
    assert!(!second.report.index.staged);
    assert!(!second.report.index.restored);
}

#[tokio::test]
async fn gate_fail_reverts_and_unprovable_timeout_report() {
    // Failing assertion reverts.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    shared
        .lock()
        .system_failures
        .insert("device".into(), vec!["assertion exploded".into()]);
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let result = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap();
    assert_eq!(result.report.outcome, ProposeOutcome::Reverted);
    assert!(!result.report.gate.satisfied);
    assert!(!result.report.index.staged);
    assert!(result.report.index.restored);
    assert_eq!(shared.lock().restore_calls, 1);
    assert!(!shared.lock().written);
    assert!(matches!(
        result.report.check.proof.full_systems,
        ProofResult::Failed { .. }
    ));

    // Unprovable closure reverts with a report.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    shared.lock().closure_error = Some(NodError::config_layer(
        "config.evaluation_failed",
        "closure failed",
    ));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let result = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap();
    assert_eq!(result.report.outcome, ProposeOutcome::Reverted);
    assert!(matches!(
        result.report.check.proof.full_systems,
        ProofResult::Unprovable { .. }
    ));

    // Timeout proof reverts and reports a retryable timeout error.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    shared.lock().closure_error = Some(NodError::config_layer(
        "config.evaluation_timeout",
        "closure timed out",
    ));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.evaluation_timeout");
    assert_eq!(error.exit_code(), 4);
    assert_eq!(shared.lock().restore_calls, 1);
    assert!(!shared.lock().written);

    // Restore failure propagates restore_failed with exact path/blob detail.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    {
        let mut state = shared.lock();
        state
            .system_failures
            .insert("device".into(), vec!["assertion failed".into()]);
        state.restore_error = Some(NodError::config_layer(
            "config.restore_failed",
            "failed to restore intent paths: nod/intents/a.json (blob abc123): io",
        ));
    }
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.restore_failed");
    assert_eq!(error.exit_code(), 1);
    assert!(error.body.message.contains("nod/intents/a.json"));
    assert!(error.body.message.contains("abc123"));
}

#[tokio::test]
async fn concurrency_lock_and_write_failures() {
    // Concurrent modification detected before keep, restored and retryable.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    shared.lock().concurrent = true;
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.concurrent_modification");
    assert_eq!(error.exit_code(), 4);
    assert!(error.body.retryable);
    assert_eq!(shared.lock().restore_calls, 1);

    // Busy workspace lock.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    shared.lock().lock_busy = true;
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.workspace_locked");
    assert_eq!(error.exit_code(), 4);
    assert!(error.body.retryable);

    // Write failure leaves no staging and is not retryable.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    shared.lock().write_error = Some(NodError::config_layer(
        "config.write_failed",
        "cannot write file",
    ));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.write_failed");
    assert_eq!(error.exit_code(), 1);
}

#[tokio::test]
async fn policy_feature_and_approval_checks_precede_any_write() {
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(&shared, FeatureSet::none(), None, "nod/intents");
    let error = config_propose(
        &ctx,
        set_input(&["a", "b"], json!(true), &["device"], false),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.feature_disabled");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().write_calls, 0);

    for (policy_text, expected_code) in [
        ("version = 1\ndefault = \"deny\"\n", "policy.denied"),
        (
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"require_approval\"\n",
            "policy.approval_required",
        ),
        (
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"host\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\nscope = { hosts = [\"web-*\"] }\neffect = \"allow\"\n",
            "policy.denied",
        ),
    ] {
        let policy =
            PolicySet::from_document(PolicyDocument::from_toml_str(policy_text).unwrap());
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            Some(policy),
            "nod/intents",
        );
        let error = config_propose(&ctx, set_input(&["a", "b"], json!(true), &["device"], false))
            .await
            .unwrap_err();
        assert_eq!(error.body.code, expected_code, "policy {policy_text}");
        assert_eq!(error.exit_code(), 3);
        assert_eq!(shared.lock().lock_calls, 0);
        assert_eq!(shared.lock().write_calls, 0);
    }
}

#[tokio::test]
async fn every_prewrite_refusal_code() {
    // anchor_missing
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        shared.lock().loader_detection = LoaderFileDetection::Missing;
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(
            &ctx,
            set_input(&["a", "b"], json!(true), &["device"], false),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "config.anchor_missing");
        assert_eq!(error.exit_code(), 3);
    }
    // loader_unrecognized
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        shared.lock().loader_detection = LoaderFileDetection::Modified {
            digest: "bad".into(),
        };
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(
            &ctx,
            set_input(&["a", "b"], json!(true), &["device"], false),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "config.loader_unrecognized");
        assert_eq!(error.exit_code(), 3);
    }
    // layout_unsupported
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "custom/intents",
        );
        let error = config_propose(
            &ctx,
            set_input(&["a", "b"], json!(true), &["device"], false),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "config.layout_unsupported");
        assert_eq!(error.exit_code(), 3);
    }
    // intent_invalid (empty scope)
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(&ctx, set_input(&["a", "b"], json!(true), &[], false))
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "config.intent_invalid");
        assert_eq!(error.exit_code(), 2);
    }
    // value_kind_unsupported
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let mut input = set_input(&["a", "b"], json!(true), &["device"], false);
        input.changes[0].value = Some(json!({"kind": "package", "data": "x"}));
        let error = config_propose(&ctx, input).await.unwrap_err();
        assert_eq!(error.body.code, "config.value_kind_unsupported");
        assert_eq!(error.exit_code(), 3);
    }
    // intent_not_found (retract unknown)
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let input = ConfigProposeInput {
            changes: vec![ProposeChangeInput {
                op: ProposeOp::Retract,
                path: Vec::new(),
                value: None,
                systems: Vec::new(),
                id: Some("missing-id".into()),
                order: None,
                selector: None,
                module: None,
                elements: None,
                keys: None,
                freeze: false,
                confirm_fallout: false,
            }],
            reason: "retract test".into(),
            dry_run: false,
            surface: None,
            undo: None,
            refresh: Vec::new(),

            brings: false,
            compare_alternatives: false,
        };
        let error = config_propose(&ctx, input).await.unwrap_err();
        assert_eq!(error.body.code, "config.intent_not_found");
        assert_eq!(error.exit_code(), 2);
    }
    // duplicate_claim
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        {
            let mut state = shared.lock();
            let mut set = IntentSet::new();
            let mut seed = document("seed", &["a", "b"], IntentOp::Set, json!(false));
            seed.reason = "seed".into();
            set.set_document(seed);
            state.revisions.insert("P".into(), set);
        }
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(
            &ctx,
            set_input(&["a", "b"], json!(true), &["device"], false),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "config.duplicate_claim");
        assert_eq!(error.exit_code(), 2);
    }
    // op_mismatch
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        shared.lock().admissibility.insert(
            "list".into(),
            nod_domain::config_intent::AdmissibilityObservation {
                declared: true,
                collection: nod_domain::config_intent::Collection::List,
                type_accepts: true,
                base_priority: Some(100),
                blocking_files: Vec::new(),
                declared_in: None,
                declaration_files: Vec::new(),
            },
        );
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(&ctx, set_input(&["list"], json!([]), &["device"], false))
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "config.op_mismatch");
        assert_eq!(error.exit_code(), 2);
    }
    // value_type_mismatch
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        shared.lock().admissibility.insert(
            "a.b".into(),
            nod_domain::config_intent::AdmissibilityObservation {
                declared: true,
                collection: nod_domain::config_intent::Collection::None,
                type_accepts: false,
                base_priority: Some(100),
                blocking_files: Vec::new(),
                declared_in: None,
                declaration_files: Vec::new(),
            },
        );
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(
            &ctx,
            set_input(&["a", "b"], json!("nope"), &["device"], false),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "config.value_type_mismatch");
        assert_eq!(error.exit_code(), 2);
    }
    // locked_by_hand and shadowed_by_hand
    for (priority, op, expected) in [
        (50, ProposeOp::Set, "config.locked_by_hand"),
        (50, ProposeOp::Override, "config.locked_by_hand"),
        (80, ProposeOp::Set, "config.shadowed_by_hand"),
    ] {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        shared.lock().admissibility.insert(
            "a.b".into(),
            nod_domain::config_intent::AdmissibilityObservation {
                declared: true,
                collection: nod_domain::config_intent::Collection::None,
                type_accepts: true,
                base_priority: Some(priority),
                blocking_files: vec!["hand.nix".into()],
                declared_in: None,
                declaration_files: Vec::new(),
            },
        );
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let mut input = set_input(&["a", "b"], json!(true), &["device"], false);
        input.changes[0].op = op;
        let error = config_propose(&ctx, input).await.unwrap_err();
        assert_eq!(error.body.code, expected, "priority {priority}");
        assert_eq!(error.exit_code(), 3);
    }
    // reserved_path
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(
            &ctx,
            set_input(
                &["nod", "intents", "enable"],
                json!(false),
                &["device"],
                false,
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "config.reserved_path");
        assert_eq!(error.exit_code(), 3);
    }
    // secret_value_refused
    {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(
            &ctx,
            set_input(&["a", "b"], json!("password=hunter2"), &["device"], false),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "config.secret_value_refused");
        assert_eq!(error.exit_code(), 3);
    }
    // preflight intent_dirty / intents_ignored / repository_unsupported
    for (code, exit) in [
        ("config.intent_dirty", 3),
        ("config.intents_ignored", 2),
        ("config.repository_unsupported", 2),
    ] {
        let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
        shared.lock().preflight_error = Some(NodError::config_layer(code, "preflight refusal"));
        let ctx = make_context(
            &shared,
            FeatureSet::with_config_layer(),
            None,
            "nod/intents",
        );
        let error = config_propose(
            &ctx,
            set_input(&["a", "b"], json!(true), &["device"], false),
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, code);
        assert_eq!(error.exit_code(), exit);
    }
}

#[tokio::test]
async fn cf4d_propose_compare_requires_brings_exit_two_before_evaluation() {
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    shared.lock().admissibility.insert(
        "a.b".into(),
        nod_domain::config_intent::AdmissibilityObservation {
            declared: true,
            collection: nod_domain::config_intent::Collection::None,
            type_accepts: true,
            base_priority: Some(100),
            blocking_files: Vec::new(),
            declared_in: None,
            declaration_files: Vec::new(),
        },
    );
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        None,
        "nod/intents",
    );
    let mut input = set_input(&["a", "b"], json!(true), &["device"], false);
    input.compare_alternatives = true;
    let error = config_propose(&ctx, input).await.unwrap_err();
    assert_eq!(error.body.code, "config.compare_requires_brings");
    assert_eq!(error.exit_code(), 2);
}

fn v2_policy(body: &str) -> PolicySet {
    PolicySet::from_document(PolicyDocument::from_toml_str(body).unwrap())
}

fn multi_input(changes: Vec<(Vec<&str>, Vec<&str>)>, reason: &str) -> ConfigProposeInput {
    ConfigProposeInput {
        changes: changes
            .into_iter()
            .map(|(path, systems)| ProposeChangeInput {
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
            })
            .collect(),
        reason: reason.into(),
        dry_run: false,
        surface: None,
        undo: None,
        refresh: Vec::new(),
        brings: false,
        compare_alternatives: false,
    }
}

#[tokio::test]
async fn cfg5a_propose_authorizes_policy_v2_subject_before_lock_and_write() {
    // Allow rule restricted to services.nginx.* permits a matching change.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"nginx\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"services.nginx.*\"]\n",
        )),
        "nod/intents",
    );
    let allowed = config_propose(
        &ctx,
        set_input(
            &["services", "nginx", "enable"],
            json!(true),
            &["device"],
            false,
        ),
    )
    .await
    .unwrap();
    assert_eq!(allowed.report.outcome, ProposeOutcome::Kept);
    assert_eq!(shared.lock().lock_calls, 1);
    assert_eq!(shared.lock().write_calls, 1);

    // Mixed boot + services proposal fails allow rule (every path required).
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"nginx\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"services.nginx.*\"]\n",
        )),
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        multi_input(
            vec![
                (vec!["boot", "loader", "enable"], vec!["device"]),
                (vec!["services", "nginx", "enable"], vec!["device"]),
            ],
            "mixed",
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.denied");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().write_calls, 0);

    // require_approval on boot fails before lock/write for propose (no
    // approval consumed by non-commit config operations).
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2_policy(
            "version = 2\ndefault = \"allow\"\n[[rules]]\nid = \"boot-gate\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"require_approval\"\noption_paths = [\"boot.*\"]\n",
        )),
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(
            &["boot", "loader", "enable"],
            json!(true),
            &["device"],
            false,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.approval_required");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);
    assert_eq!(shared.lock().write_calls, 0);

    // Surface restriction mismatch.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"hm\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nsurfaces = [\"home-manager\"]\noption_paths = [\"boot.*\"]\n",
        )),
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(
            &["boot", "loader", "enable"],
            json!(true),
            &["device"],
            false,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.denied");
    assert_eq!(shared.lock().lock_calls, 0);

    // max_hosts counts subject systems (two explicit systems).
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"one\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\nmax_hosts = 1\noption_paths = [\"boot.*\"]\n",
        )),
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(
            &["boot", "loader", "enable"],
            json!(true),
            &["device", "sibling"],
            false,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.max_hosts");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);

    // Closed maintenance window (use a different UTC weekday than today).
    let tomorrow = chrono::Utc::now().date_naive() + chrono::Duration::days(1);
    let day = match chrono::Datelike::weekday(&tomorrow) {
        chrono::Weekday::Mon => "Mon",
        chrono::Weekday::Tue => "Tue",
        chrono::Weekday::Wed => "Wed",
        chrono::Weekday::Thu => "Thu",
        chrono::Weekday::Fri => "Fri",
        chrono::Weekday::Sat => "Sat",
        chrono::Weekday::Sun => "Sun",
    };
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2_policy(&format!(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"window\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"boot.*\"]\nwindows = [{{ days = [\"{day}\"], start = \"00:00\", end = \"23:59\", timezone = \"UTC\" }}]\n"
        ))),
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(
            &["boot", "loader", "enable"],
            json!(true),
            &["device"],
            false,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.window_closed");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);

    // Subject bound refuses instead of truncating.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2_policy("version = 2\ndefault = \"allow\"\n")),
        "nod/intents",
    );
    let too_many = ConfigProposeInput {
        changes: (0..=1024)
            .map(|index| ProposeChangeInput {
                op: ProposeOp::Set,
                path: vec!["services".to_string(), format!("svc{index}")],
                value: Some(json!({ "kind": "literal", "data": true })),
                systems: vec!["device".into()],
                id: None,
                order: None,
                selector: None,
                module: None,
                elements: None,
                keys: None,
                freeze: false,
                confirm_fallout: false,
            })
            .collect(),
        reason: "too many paths".into(),
        dry_run: false,
        surface: None,
        undo: None,
        refresh: Vec::new(),
        brings: false,
        compare_alternatives: false,
    };
    let error = config_propose(&ctx, too_many).await.unwrap_err();
    assert_eq!(error.body.code, "config.policy_subject_too_large");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);

    // Intents unreadable for a retract subject fails closed.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    shared.lock().read_intents_error = Some(NodError::config_layer(
        "config.repository_unsupported",
        "cannot read intents",
    ));
    let ctx = make_context(
        &shared,
        FeatureSet::with_config_layer(),
        Some(v2_policy(
            "version = 2\ndefault = \"deny\"\n[[rules]]\nid = \"allow\"\nactors = [\"*\"]\ncapabilities = [\"config_propose\"]\neffect = \"allow\"\noption_paths = [\"boot.*\"]\n",
        )),
        "nod/intents",
    );
    let retract = ConfigProposeInput {
        changes: vec![ProposeChangeInput {
            op: ProposeOp::Retract,
            path: Vec::new(),
            value: None,
            systems: Vec::new(),
            id: Some("missing".into()),
            order: None,
            selector: None,
            module: None,
            elements: None,
            keys: None,
            freeze: false,
            confirm_fallout: false,
        }],
        reason: "retract".into(),
        dry_run: false,
        surface: None,
        undo: None,
        refresh: Vec::new(),
        brings: false,
        compare_alternatives: false,
    };
    let error = config_propose(&ctx, retract).await.unwrap_err();
    assert_eq!(error.body.code, "config.policy_subject_unavailable");
    assert_eq!(error.exit_code(), 3);
    assert_eq!(shared.lock().lock_calls, 0);

    // Feature gate still refuses before policy evaluation.
    let shared = Shared(Arc::new(Mutex::new(FakeState::new())));
    let ctx = make_context(
        &shared,
        FeatureSet::none(),
        Some(v2_policy("version = 2\ndefault = \"deny\"\n")),
        "nod/intents",
    );
    let error = config_propose(
        &ctx,
        set_input(
            &["boot", "loader", "enable"],
            json!(true),
            &["device"],
            false,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.feature_disabled");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(shared.lock().lock_calls, 0);
}
