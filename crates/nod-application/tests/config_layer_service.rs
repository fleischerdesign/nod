//! Application-level CFG-2 tests with fake source/surface adapters.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use async_trait::async_trait;
use nod_application::config_layer::{ConfigLayerService, FeatureSet};
use nod_application::context::AppContext;
use nod_application::operations::config::{
    config_check, config_explain, ConfigCheckInput, ConfigExplainInput,
};
use nod_application::operations::OperationsContext;
use nod_domain::config_layer::{
    reason, CheckStatus, ConfigPath, Definition, DefinitionOwner, DerivedState, EvalEnvironment,
    EvalLimits, MarkerObservation, Observation, ObservationSummary, OptionDescriptor, OptionPath,
    OriginStatus, ProofReason, ProofResult, RawDetail, SourceState, SourceSummary, Strength,
    SurfaceCapabilities, SurfaceQuery, SystemRef, ValuePath, ValueRepr,
};
use nod_domain::errors::NodError;
use nod_domain::gitops::SourceSnapshot;
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::ports::config_layer::{
    EvalCachePort, EvaluationPort, IntentRecord, IntentScan, SourceFetchPort, SurfaceAdapterPort,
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

fn source_state(revision: &str, dirty: bool, untracked: u32) -> SourceState {
    SourceState {
        snapshot: SourceSnapshot {
            revision: revision.to_string(),
            source_path: PathBuf::from("/tmp/fake-source"),
            digest: Some(format!("sha256-{revision}")),
            pinned: true,
        },
        dirty,
        untracked_count: untracked,
        untracked_included: false,
        tree: if dirty {
            None
        } else {
            Some(format!("tree-{revision}"))
        },
    }
}

#[derive(Clone)]
struct FakeSource {
    base_commit: String,
    head: Option<String>,
    base_state: SourceState,
    candidate_state: SourceState,
    base_error: Option<NodError>,
    scan: Option<IntentScan>,
}

impl FakeSource {
    fn new() -> Self {
        Self {
            base_commit: "base-rev".to_string(),
            head: Some("cand-rev".to_string()),
            base_state: source_state("base-rev", false, 0),
            candidate_state: source_state("cand-rev", true, 1),
            base_error: None,
            scan: None,
        }
    }
}

#[async_trait]
impl SourceFetchPort for FakeSource {
    async fn resolve_revision(&self, _: &Path, rev: &str) -> Result<String, NodError> {
        if rev == "bad" {
            return Err(NodError::config_layer(
                "config.base_unavailable",
                "bad revision",
            ));
        }
        Ok(self.base_commit.clone())
    }

    async fn source_at_revision(&self, _: &Path, rev: &str) -> Result<SourceState, NodError> {
        if rev == "bad" {
            return Err(NodError::config_layer(
                "config.base_unavailable",
                "bad revision",
            ));
        }
        if let Some(error) = &self.base_error {
            return Err(error.clone());
        }
        let mut state = self.base_state.clone();
        state.snapshot.revision = self.base_commit.clone();
        Ok(state)
    }

    async fn working_tree_source(&self, _: &Path) -> Result<SourceState, NodError> {
        Ok(self.candidate_state.clone())
    }

    async fn head_revision(&self, _: &Path) -> Result<Option<String>, NodError> {
        Ok(self.head.clone())
    }

    async fn scan_intents(&self, _: &Path) -> Result<Option<IntentScan>, NodError> {
        Ok(self.scan.clone())
    }
}

fn query_key(system: &str, query: &SurfaceQuery) -> String {
    let suffix = match query {
        SurfaceQuery::Marker => "marker".to_string(),
        SurfaceQuery::Option { path, .. } => format!("option:{}", path.display_dotted()),
        SurfaceQuery::OptionInventory { under, .. } => format!(
            "inventory:{}",
            under
                .as_ref()
                .map(OptionPath::display_dotted)
                .unwrap_or_default()
        ),
        SurfaceQuery::Value { path, .. } => format!(
            "value:{}|{}",
            path.option.display_dotted(),
            path.below.join(".")
        ),
        SurfaceQuery::LoaderInfo => "loader".to_string(),
        SurfaceQuery::Admissibility { path, .. } => {
            format!("admissibility:{}", path.display_dotted())
        }
        SurfaceQuery::SystemClosure { .. } => "closure".to_string(),
        SurfaceQuery::ModuleGraph { modules } => format!(
            "module_graph:{}",
            modules
                .iter()
                .map(|module| format!("{}:{}", module.kind.as_str(), module.path))
                .collect::<Vec<_>>()
                .join(",")
        ),
        SurfaceQuery::OptionPaths => "option_paths".to_string(),
        SurfaceQuery::PackageValue { path } => {
            format!("package_value:{}", path.display_dotted())
        }
        SurfaceQuery::DefinitionIndex { .. } => "definition_index".to_string(),
        SurfaceQuery::OptionValues { .. } => "option_values".to_string(),
        SurfaceQuery::RepoOptionIndex => "repo_option_index".to_string(),
    };
    format!("{system}|{suffix}")
}

struct FakeSurface {
    surface_id: String,
    capabilities: SurfaceCapabilities,
    env: Result<EvalEnvironment, NodError>,
    systems: Vec<SystemRef>,
    base_discovery_fails: bool,
    queries: HashMap<String, Result<Observation, NodError>>,
    base_views: HashMap<String, Result<Observation, NodError>>,
    unsupported: Vec<String>,
    query_calls: AtomicUsize,
    env_calls: AtomicUsize,
    discover_calls: AtomicUsize,
}

impl FakeSurface {
    fn new() -> Self {
        Self {
            surface_id: "nixos".to_string(),
            capabilities: SurfaceCapabilities {
                base_view: false,
                structural_marker: false,
                per_instance_origin: false,
                structured_types: true,
                hidden_systems: false,
            },
            env: Ok(EvalEnvironment {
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
            }),
            systems: vec![system("alpha")],
            base_discovery_fails: false,
            queries: HashMap::new(),
            base_views: HashMap::new(),
            unsupported: Vec::new(),
            query_calls: AtomicUsize::new(0),
            env_calls: AtomicUsize::new(0),
            discover_calls: AtomicUsize::new(0),
        }
    }

    fn set_query(
        &mut self,
        source_rev: &str,
        system_name: &str,
        query: &SurfaceQuery,
        value: Result<Observation, NodError>,
    ) {
        self.queries.insert(
            format!("{source_rev}|{}", query_key(system_name, query)),
            value,
        );
    }

    fn set_option(
        &mut self,
        source_rev: &str,
        system_name: &str,
        path: &str,
        obs: OptionObservation,
    ) {
        let path =
            OptionPath::new(path.split('.').map(str::to_string).collect::<Vec<_>>()).unwrap();
        self.set_query(
            source_rev,
            system_name,
            &SurfaceQuery::Option {
                path,
                include_descriptor: true,
                include_definitions: true,
            },
            Ok(obs.into_observation()),
        );
    }

    fn set_base_view(&mut self, system_name: &str, path: &str, obs: OptionObservation) {
        let path =
            OptionPath::new(path.split('.').map(str::to_string).collect::<Vec<_>>()).unwrap();
        let query = SurfaceQuery::Option {
            path,
            include_descriptor: true,
            include_definitions: true,
        };
        self.base_views
            .insert(query_key(system_name, &query), Ok(obs.into_observation()));
    }
}

#[async_trait]
impl SurfaceAdapterPort for FakeSurface {
    fn surface_id(&self) -> &str {
        &self.surface_id
    }

    fn capabilities(&self) -> SurfaceCapabilities {
        self.capabilities
    }

    async fn eval_environment(&self, _source: &SourceState) -> Result<EvalEnvironment, NodError> {
        self.env_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.env.clone()
    }

    async fn discover_systems(
        &self,
        source: &SourceState,
        _env: &EvalEnvironment,
    ) -> Result<Vec<SystemRef>, NodError> {
        self.discover_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if source.snapshot.revision.starts_with("base") && self.base_discovery_fails {
            return Err(NodError::config_layer(
                "config.evaluation_failed",
                "simulated base discovery failure",
            ));
        }
        Ok(self.systems.clone())
    }

    async fn query(
        &self,
        source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
        _env: &EvalEnvironment,
        _raw: bool,
    ) -> Result<Observation, NodError> {
        self.query_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let key = format!(
            "{}|{}",
            source.snapshot.revision,
            query_key(&system.name, query)
        );
        match self.queries.get(&key) {
            Some(result) => result.clone(),
            None if matches!(query, SurfaceQuery::Option { .. }) => {
                Ok(OptionObservation::undefined().into_observation())
            }
            None => Err(NodError::config_layer(
                "config.invalid_result",
                format!("unconfigured fake query {key}"),
            )),
        }
    }

    async fn query_base_view(
        &self,
        _source: &SourceState,
        system: &SystemRef,
        query: &SurfaceQuery,
        _env: &EvalEnvironment,
        _raw: bool,
    ) -> Result<Observation, NodError> {
        self.query_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let key = query_key(&system.name, query);
        match self.base_views.get(&key) {
            Some(result) => result.clone(),
            None => Err(NodError::config_layer(
                "config.invalid_result",
                format!("unconfigured fake base-view query {key}"),
            )),
        }
    }

    fn discovered_via(&self) -> String {
        "nixosConfigurations".to_string()
    }

    fn coverage_limitations(&self) -> Vec<String> {
        vec!["hidden_systems_not_discovered".to_string()]
    }

    fn unsupported_surfaces(&self) -> Vec<String> {
        self.unsupported.clone()
    }
}

fn system(name: &str) -> SystemRef {
    SystemRef {
        surface_id: "nixos".to_string(),
        name: name.to_string(),
        closure_attr: format!("nixosConfigurations.{name}.config.system.build.toplevel"),
    }
}

#[derive(Clone)]
struct OptionObservation {
    descriptor: Option<OptionDescriptor>,
    observation: ObservationSummary,
    raw: Option<RawDetail>,
}

impl OptionObservation {
    fn new(value: ValueRepr, definitions: Vec<Definition>) -> Self {
        Self {
            descriptor: Some(descriptor()),
            observation: ObservationSummary {
                defined: !definitions.is_empty(),
                value,
                definitions,
                effective_priority: None,
                origin_status: OriginStatus::available(false),
            },
            raw: None,
        }
    }

    fn undefined() -> Self {
        Self {
            descriptor: None,
            observation: ObservationSummary::not_declared(reason::OPTION_NOT_DECLARED),
            raw: None,
        }
    }

    fn with_descriptor(mut self, descriptor: OptionDescriptor) -> Self {
        self.descriptor = Some(descriptor);
        self
    }

    fn into_observation(self) -> Observation {
        Observation::Option {
            descriptor: self.descriptor,
            observation: self.observation,
            raw: self.raw,
        }
    }
}

fn descriptor() -> OptionDescriptor {
    OptionDescriptor {
        type_name: "bool".to_string(),
        structured: true,
        read_only: false,
        merge_strategy: "nixos".to_string(),
        destructive: false,
        privileged: false,
        value_paths_allowed: false,
        description: Some("Option description".to_string()),
        declared_in: None,
        declaration_files: Vec::new(),
    }
}

fn def(
    file: Option<&str>,
    priority: Option<i64>,
    owner: DefinitionOwner,
    effective: bool,
) -> Definition {
    Definition::new(
        file.map(str::to_string),
        None,
        priority,
        owner,
        effective,
        Some(ValueRepr::json(serde_json::json!(true))),
    )
}

fn json_obs(value: serde_json::Value) -> OptionObservation {
    OptionObservation::new(
        ValueRepr::json(value),
        vec![def(
            Some("hand.nix"),
            Some(100),
            DefinitionOwner::Hand,
            true,
        )],
    )
}

fn inventory(paths: &[&str], source_rev: &str, surface: &mut FakeSurface) {
    let paths: Vec<OptionPath> = paths
        .iter()
        .map(|path| {
            OptionPath::new(path.split('.').map(str::to_string).collect::<Vec<_>>()).unwrap()
        })
        .collect();
    let descriptors = vec![descriptor(); paths.len()];
    surface.set_query(
        source_rev,
        "alpha",
        &SurfaceQuery::OptionInventory {
            under: None,
            include_values: false,
        },
        Ok(Observation::Inventory {
            paths,
            descriptors,
            raw: None,
        }),
    );
}

fn context(
    source: FakeSource,
    surface: FakeSurface,
    features: FeatureSet,
    policy: Option<PolicySet>,
) -> OperationsContext {
    let surface: Arc<dyn SurfaceAdapterPort> = Arc::new(surface);
    let service = ConfigLayerService::new(
        Arc::new(source),
        vec![surface],
        "nod/intents",
        EvalLimits::default(),
    );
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

fn enabled() -> FeatureSet {
    FeatureSet::with_config_layer()
}

fn check_input(paths: &[&str]) -> ConfigCheckInput {
    ConfigCheckInput {
        base: Some("HEAD".to_string()),
        surface: None,
        system: None,
        paths: paths
            .iter()
            .map(|path| path.split('.').map(str::to_string).collect())
            .collect(),
        raw: false,
        depth: nod_domain::config_layer::CheckDepth::Interactive,
        brings: false,
        compare_alternatives: false,
    }
}

fn explain_input(option: &str) -> ConfigExplainInput {
    ConfigExplainInput {
        option: option.split('.').map(str::to_string).collect(),
        surface: None,
        system: None,
        base: None,
        raw: false,
    }
}

#[tokio::test]
async fn paired_hand_change_check_and_explain() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    surface.set_option(
        "base-rev",
        "alpha",
        "services.foo.enable",
        json_obs(serde_json::json!(true)),
    );
    surface.set_option(
        "cand-rev",
        "alpha",
        "services.foo.enable",
        json_obs(serde_json::json!(false)),
    );
    let ctx = context(source, surface, enabled(), None);
    let output = config_check(&ctx, check_input(&["services.foo.enable"]))
        .await
        .unwrap();
    let report = output.report;
    assert_eq!(report.status, CheckStatus::Proven);
    assert_eq!(report.systems.len(), 1);
    let system = &report.systems[0];
    assert_eq!(system.status, CheckStatus::Proven);
    assert_eq!(system.changes.len(), 1);
    let change = &system.changes[0];
    assert_eq!(
        change.change,
        nod_domain::config_layer::ChangeKind::Modified
    );
    assert_eq!(change.state, DerivedState::EffectiveSole);
    assert_eq!(system.proof.value_paired, ProofResult::Proven);
    assert!(
        matches!(system.proof.structural, ProofResult::NotEvaluated { ref reason } if reason.code == "no_anchor")
    );
    assert!(matches!(
        system.proof.isolation_closure,
        ProofResult::NotEvaluated { ref reason } if reason.code == "deferred_cfg4_closure_proof"
    ));

    let ctx_paired = context(
        FakeSource::new(),
        {
            let mut s = FakeSurface::new();
            s.set_option(
                "base-rev",
                "alpha",
                "services.foo.enable",
                json_obs(serde_json::json!(true)),
            );
            s.set_option(
                "cand-rev",
                "alpha",
                "services.foo.enable",
                json_obs(serde_json::json!(false)),
            );
            s
        },
        enabled(),
        None,
    );
    let mut input = explain_input("services.foo.enable");
    input.base = Some("HEAD".to_string());
    let explain = config_explain(&ctx_paired, input).await.unwrap().report;
    assert_eq!(explain.systems.len(), 1);
    assert_eq!(explain.systems[0].state, DerivedState::EffectiveSole);
    assert!(explain.systems[0].base_observation.is_some());
    assert_eq!(explain.reach.defined_on, vec!["alpha"]);
    let _ = ctx;
}

#[tokio::test]
async fn already_set_and_no_changes() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    let value = serde_json::json!(true);
    surface.set_option(
        "base-rev",
        "alpha",
        "services.foo.enable",
        json_obs(value.clone()),
    );
    let mut candidate = json_obs(value);
    candidate.observation.definitions.push(def(
        Some("extra.nix"),
        Some(200),
        DefinitionOwner::Hand,
        false,
    ));
    surface.set_option("cand-rev", "alpha", "services.foo.enable", candidate);
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["services.foo.enable"]))
        .await
        .unwrap()
        .report;
    assert_eq!(report.status, CheckStatus::Proven);
    let change = &report.systems[0].changes[0];
    assert_eq!(change.state, DerivedState::AlreadySet);
    assert_eq!(
        change.change,
        nod_domain::config_layer::ChangeKind::Modified
    );

    // Identical clean tree returns no_changes without querying the surface.
    let mut clean = FakeSource::new();
    clean.head = Some("base-rev".to_string());
    clean.candidate_state = source_state("base-rev", false, 2);
    let mut surface = FakeSurface::new();
    surface.set_option(
        "base-rev",
        "alpha",
        "services.foo.enable",
        json_obs(serde_json::json!(true)),
    );
    let app = context(clean, surface, enabled(), None);
    let report = config_check(&app, check_input(&["services.foo.enable"]))
        .await
        .unwrap()
        .report;
    assert_eq!(report.status, CheckStatus::NoChanges);
    assert!(report.systems.is_empty());
    assert_eq!(report.candidate.untracked.count, 2);
    assert!(!report.candidate.untracked.included);
    assert!(
        matches!(report.proof.schema_syntax, ProofResult::NotEvaluated { ref reason } if reason.code == "base_equal")
    );
}

#[tokio::test]
async fn conflicting_invalid_and_shadowed_states_fail_level_two() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    let base = json_obs(serde_json::json!(true));
    let mut candidate = json_obs(serde_json::json!(true));
    candidate.observation.value = ValueRepr::unavailable(reason::CONFLICTING_DEFINITIONS);
    candidate.observation.definitions.push(def(
        Some("hand2.nix"),
        Some(100),
        DefinitionOwner::Hand,
        true,
    ));
    surface.set_option("base-rev", "alpha", "a.b", base.clone());
    surface.set_option("cand-rev", "alpha", "a.b", candidate);
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert_eq!(report.status, CheckStatus::Failed);
    assert!(matches!(
        report.systems[0].changes[0].state,
        DerivedState::Conflicting { .. }
    ));
    assert!(matches!(
        report.proof.value_paired,
        ProofResult::Failed { .. }
    ));

    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    let mut invalid = json_obs(serde_json::json!(true));
    invalid.observation.value = ValueRepr::unavailable(reason::INVALID_TYPE);
    surface.set_option("base-rev", "alpha", "a.b", base.clone());
    surface.set_option("cand-rev", "alpha", "a.b", invalid);
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert_eq!(report.status, CheckStatus::Failed);
    assert!(matches!(
        report.systems[0].changes[0].state,
        DerivedState::Invalid { .. }
    ));

    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    let mut nod_def = def(
        Some("nod/intents/one.json"),
        Some(100),
        DefinitionOwner::Nod,
        false,
    );
    nod_def.value = None;
    let mut hand_force = def(Some("hand.nix"), Some(50), DefinitionOwner::Hand, true);
    hand_force.value = None;
    let mut shadowed = OptionObservation::new(
        ValueRepr::json(serde_json::json!(true)),
        vec![nod_def, hand_force],
    );
    shadowed.observation.effective_priority = Some(50);
    surface.set_option("base-rev", "alpha", "a.b", base);
    surface.set_option("cand-rev", "alpha", "a.b", shadowed);
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert_eq!(report.status, CheckStatus::Failed);
    assert_eq!(
        report.systems[0].changes[0].state,
        DerivedState::Shadowed {
            files: vec!["hand.nix".to_string()],
            priority: Some(50)
        }
    );
}

#[tokio::test]
async fn overrules_hand_requires_base_view_and_reports_shadowed_hand() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    surface.capabilities.base_view = true;
    let base = json_obs(serde_json::json!(true));
    let mut candidate = OptionObservation::new(
        ValueRepr::json(serde_json::json!(false)),
        vec![def(
            Some("nod/intents/one.json"),
            Some(50),
            DefinitionOwner::Nod,
            true,
        )],
    );
    candidate.observation.effective_priority = Some(50);
    surface.set_option("base-rev", "alpha", "a.b", base.clone());
    surface.set_option("cand-rev", "alpha", "a.b", candidate.clone());
    surface.set_base_view("alpha", "a.b", base);
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert_eq!(
        report.systems[0].changes[0].state,
        DerivedState::OverrulesHand {
            files: vec!["hand.nix".to_string()],
            shadowed_hand: true
        }
    );
    assert_eq!(report.status, CheckStatus::Proven);
    assert!(report.base_view.available);
    assert!(report.base_view.used);

    // Without base view the same effective nod definition is unprovable.
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    surface.set_option(
        "base-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    surface.set_option("cand-rev", "alpha", "a.b", candidate);
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert_eq!(
        report.systems[0].changes[0].state,
        DerivedState::unprovable(reason::HAND_UNDER_OVERRIDE_UNVERIFIED)
    );
    assert_eq!(report.status, CheckStatus::Unprovable);
}

#[tokio::test]
async fn missing_origin_and_failing_system_honest_states() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    let mut missing = json_obs(serde_json::json!(true));
    missing.observation.definitions.clear();
    missing.observation.origin_status = OriginStatus::unavailable("no metadata", false);
    missing.observation.defined = true;
    surface.set_option("cand-rev", "alpha", "a.b", missing);
    let ctx = context(source, surface, enabled(), None);
    let explain = config_explain(&ctx, explain_input("a.b"))
        .await
        .unwrap()
        .report;
    assert!(matches!(
        &explain.systems[0].state,
        DerivedState::Unprovable { reason } if reason.code == reason::ORIGIN_UNAVAILABLE
    ));
    let observation = explain.systems[0].observation.as_ref().unwrap();
    assert!(!observation.origin_status.available);
    assert!(observation.definitions.is_empty());

    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    surface.systems = vec![system("alpha"), system("beta")];
    surface.set_option(
        "cand-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    surface.set_query(
        "cand-rev",
        "beta",
        &SurfaceQuery::Option {
            path: OptionPath::new(vec!["a".into(), "b".into()]).unwrap(),
            include_descriptor: true,
            include_definitions: true,
        },
        Err(NodError::config_layer(
            "config.evaluation_failed",
            "simulated failure",
        )),
    );
    let ctx = context(source, surface, enabled(), None);
    let explain = config_explain(&ctx, explain_input("a.b"))
        .await
        .unwrap()
        .report;
    let beta = explain
        .systems
        .iter()
        .find(|report| report.system.name == "beta")
        .unwrap();
    assert_eq!(beta.status, CheckStatus::NotEvaluated);
    assert!(explain
        .reach
        .not_evaluated
        .iter()
        .any(|entry| entry.system == "beta"));
}

#[tokio::test]
async fn feature_gate_lock_failure_and_policy() {
    let source = FakeSource::new();
    let surface = FakeSurface::new();
    let disabled = context(source, surface, FeatureSet::none(), None);
    let error = config_check(&disabled, check_input(&[])).await.unwrap_err();
    assert_eq!(error.body.code, "config.feature_disabled");
    assert_eq!(
        error.body.kind,
        nod_application::contract::ErrorKind::Config
    );
    assert_eq!(error.exit_code(), 2);
    let error = config_explain(&disabled, explain_input("a.b"))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.feature_disabled");

    // Lock preflight failure becomes a failed check report and an explain error.
    let mut source = FakeSource::new();
    source.base_commit = "base-rev".to_string();
    let mut surface = FakeSurface::new();
    surface.env = Err(NodError::config_layer(
        "config.lock_unusable",
        "read-only lock preflight failed",
    ));
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert_eq!(report.status, CheckStatus::Failed);
    assert!(matches!(
        report.proof.schema_syntax,
        ProofResult::Failed { ref failures } if failures[0].code == "lock_unusable"
    ));
    let error = config_explain(&ctx, explain_input("a.b"))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.lock_unusable");
    assert_eq!(error.exit_code(), 2);

    // Policy deny, host-scoped rule not matching empty host list, and
    // require_approval fail closed before evaluation.
    for (policy_text, expected_code) in [
        ("version = 1\ndefault = \"deny\"\n", "policy.denied"),
        (
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"host\"\nactors = [\"*\"]\ncapabilities = [\"config_check\"]\nscope = { hosts = [\"web-*\"] }\neffect = \"allow\"\n",
            "policy.denied",
        ),
        (
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"approve\"\nactors = [\"*\"]\ncapabilities = [\"config_check\"]\neffect = \"require_approval\"\n",
            "policy.approval_required",
        ),
    ] {
        let policy = PolicySet::from_document(PolicyDocument::from_toml_str(policy_text).unwrap());
        let source = FakeSource::new();
        let surface = FakeSurface::new();
        let ctx = context(source, surface, enabled(), Some(policy));
        let error = config_check(&ctx, check_input(&[])).await.unwrap_err();
        assert_eq!(error.body.code, expected_code, "policy {policy_text}");
        assert_eq!(error.exit_code(), 3);
    }
    let allow = PolicySet::from_document(
        PolicyDocument::from_toml_str(
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"allow\"\nactors = [\"*\"]\ncapabilities = [\"config_check\"]\neffect = \"allow\"\n",
        )
        .unwrap(),
    );
    let mut surface = FakeSurface::new();
    surface.set_option(
        "base-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    surface.set_option(
        "cand-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    let ctx = context(FakeSource::new(), surface, enabled(), Some(allow));
    assert!(config_check(&ctx, check_input(&["a.b"])).await.is_ok());
}

#[tokio::test]
async fn structural_level_marker_matches_scans_and_i2_checks() {
    let scan = IntentScan {
        intents: vec![IntentRecord {
            id: "one".to_string(),
            systems: None,
        }],
    };
    let mut source = FakeSource::new();
    source.scan = Some(scan);
    source.systems_with_multiple();
    let mut surface = FakeSurface::new();
    surface.capabilities.structural_marker = true;
    surface.systems = vec![system("alpha"), system("beta")];
    // Marker matches on both.
    for name in ["alpha", "beta"] {
        surface.set_query(
            "cand-rev",
            name,
            &SurfaceQuery::Marker,
            Ok(Observation::Marker(MarkerObservation {
                present: true,
                ids: vec!["one".to_string()],
            })),
        );
        surface.set_option("base-rev", name, "a.b", json_obs(serde_json::json!(true)));
        surface.set_option("cand-rev", name, "a.b", json_obs(serde_json::json!(true)));
    }
    let ctx = context(source.clone(), surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert_eq!(report.proof.structural, ProofResult::Proven);

    // Mismatch fails structural.
    let mut source = FakeSource::new();
    source.scan = Some(IntentScan {
        intents: vec![IntentRecord {
            id: "one".to_string(),
            systems: None,
        }],
    });
    let mut surface = FakeSurface::new();
    surface.capabilities.structural_marker = true;
    surface.set_query(
        "cand-rev",
        "alpha",
        &SurfaceQuery::Marker,
        Ok(Observation::Marker(MarkerObservation {
            present: true,
            ids: vec!["two".to_string()],
        })),
    );
    surface.set_option(
        "base-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    surface.set_option(
        "cand-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert!(matches!(
        report.proof.structural,
        ProofResult::Failed { ref failures } if failures[0].code == "marker_mismatch"
    ));
    assert_eq!(report.status, CheckStatus::Failed);

    // Unparseable intent scan is deferred, never proven.
    let mut source = FakeSource::new();
    source.scan = None;
    let mut surface = FakeSurface::new();
    surface.capabilities.structural_marker = true;
    surface.set_query(
        "cand-rev",
        "alpha",
        &SurfaceQuery::Marker,
        Ok(Observation::Marker(MarkerObservation {
            present: true,
            ids: vec![],
        })),
    );
    surface.set_option(
        "base-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    surface.set_option(
        "cand-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    let ctx = context(source, surface, enabled(), None);
    let report = config_check(&ctx, check_input(&["a.b"]))
        .await
        .unwrap()
        .report;
    assert!(matches!(
        report.proof.structural,
        ProofResult::NotEvaluated { ref reason } if reason.code == "intent_schema_deferred"
    ));
    assert_eq!(report.status, CheckStatus::Unprovable);

    // I2: --on alpha and beta changes the same path -> failed listing beta.
    let mut source = FakeSource::new();
    source.systems_with_multiple();
    let mut surface = FakeSurface::new();
    surface.systems = vec![system("alpha"), system("beta")];
    surface.set_option(
        "base-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    surface.set_option(
        "cand-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(false)),
    );
    surface.set_option("base-rev", "beta", "a.b", json_obs(serde_json::json!(true)));
    surface.set_option(
        "cand-rev",
        "beta",
        "a.b",
        json_obs(serde_json::json!(false)),
    );
    let ctx = context(source, surface, enabled(), None);
    let mut input = check_input(&["a.b"]);
    input.system = Some("alpha".to_string());
    let report = config_check(&ctx, input).await.unwrap().report;
    assert!(matches!(
        report.proof.isolation_target_path,
        ProofResult::Failed { ref failures }
            if failures.iter().any(|failure| failure.system.as_deref() == Some("beta"))
    ));
    assert_eq!(report.status, CheckStatus::Failed);
}

trait FakeSourceExt {
    fn systems_with_multiple(&mut self);
}

impl FakeSourceExt for FakeSource {
    fn systems_with_multiple(&mut self) {
        self.head = Some("cand-rev".to_string());
        self.base_commit = "base-rev".to_string();
    }
}

#[tokio::test]
async fn explain_value_path_reach_and_target_scope() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    surface.systems = vec![system("alpha"), system("beta")];
    let mut freeform = descriptor();
    freeform.type_name = "attrsOf".to_string();
    freeform.value_paths_allowed = true;
    surface.set_option(
        "cand-rev",
        "alpha",
        "services.foo.settings",
        OptionObservation::new(
            ValueRepr::json(serde_json::json!({"a": {"b": 1}})),
            vec![def(
                Some("hand.nix"),
                Some(100),
                DefinitionOwner::Hand,
                true,
            )],
        )
        .with_descriptor(freeform.clone()),
    );
    // beta lacks services.foo.settings.
    surface.set_option(
        "cand-rev",
        "alpha",
        "services.foo.settings.a.b",
        OptionObservation::undefined(),
    );
    surface.set_query(
        "cand-rev",
        "alpha",
        &SurfaceQuery::Value {
            path: ValuePath::new(
                OptionPath::new(vec!["services".into(), "foo".into(), "settings".into()]).unwrap(),
                vec!["a".into(), "b".into()],
            )
            .unwrap(),
            include_definitions: true,
        },
        Ok(Observation::Value {
            observation: ObservationSummary {
                defined: true,
                value: ValueRepr::json(serde_json::json!(1)),
                definitions: vec![def(
                    Some("hand.nix"),
                    Some(100),
                    DefinitionOwner::Hand,
                    true,
                )],
                effective_priority: None,
                origin_status: OriginStatus::available(false),
            },
            raw: None,
        }),
    );
    let ctx = context(source, surface, enabled(), None);
    let explain = config_explain(&ctx, explain_input("services.foo.settings.a.b"))
        .await
        .unwrap()
        .report;
    assert_eq!(
        explain.path,
        ConfigPath::value(
            ValuePath::new(
                OptionPath::new(vec!["services".into(), "foo".into(), "settings".into()]).unwrap(),
                vec!["a".into(), "b".into()]
            )
            .unwrap()
        )
    );
    assert!(explain.descriptor.is_none());
    assert_eq!(explain.systems.len(), 2);
    assert_eq!(explain.systems[0].state, DerivedState::EffectiveSole);
    assert!(explain
        .reach
        .not_evaluated
        .iter()
        .any(|entry| entry.system == "beta"));
    assert_eq!(explain.reach.defined_on, vec!["alpha"]);

    // Missing exact option yields config.option_not_found with details.
    let ctx = context(
        FakeSource::new(),
        {
            let mut s = FakeSurface::new();
            s.set_option(
                "cand-rev",
                "alpha",
                "missing.option",
                OptionObservation::undefined(),
            );
            s
        },
        enabled(),
        None,
    );
    let error = config_explain(&ctx, explain_input("missing.option"))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.option_not_found");
    assert_eq!(error.exit_code(), 2);
    assert!(error.body.details.is_some());
}

#[tokio::test]
async fn base_failure_keeps_candidate_observation_and_reports_unprovable() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    surface.base_discovery_fails = true;
    surface.set_option(
        "cand-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    let ctx = context(source, surface, enabled(), None);
    let mut input = explain_input("a.b");
    input.base = Some("HEAD".to_string());
    let explain = config_explain(&ctx, input).await.unwrap().report;
    let system = &explain.systems[0];
    assert!(system.observation.is_some());
    assert!(system.base_observation.is_none());
    assert_eq!(
        system.state,
        DerivedState::unprovable(reason::BASE_EVALUATION_FAILED)
    );
    let mut input = check_input(&["a.b"]);
    input.base = Some("HEAD".to_string());
    let report = config_check(&ctx, input).await.unwrap().report;
    assert_eq!(report.systems[0].status, CheckStatus::NotEvaluated);
    assert_eq!(report.status, CheckStatus::Unprovable);
}

#[tokio::test]
async fn unsupported_surface_and_no_systems() {
    let source = FakeSource::new();
    let surface = FakeSurface::new();
    let ctx = context(source, surface, enabled(), None);
    let error = config_check(
        &ctx,
        ConfigCheckInput {
            surface: Some("home-manager".to_string()),
            ..check_input(&[])
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "config.unsupported_surface");
    assert_eq!(error.exit_code(), 3);

    let mut source = FakeSource::new();
    source.base_commit = "base-rev".to_string();
    let mut surface = FakeSurface::new();
    surface.systems.clear();
    let ctx = context(source, surface, enabled(), None);
    let error = config_check(&ctx, check_input(&[])).await.unwrap_err();
    assert_eq!(error.body.code, "config.no_systems");
    assert_eq!(error.exit_code(), 2);
}

#[tokio::test]
async fn redaction_and_raw_detail_bounds() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    let mut obs = OptionObservation::new(
        ValueRepr::redacted("secret_pattern"),
        vec![def(
            Some("hand.nix"),
            Some(100),
            DefinitionOwner::Hand,
            true,
        )],
    );
    obs.raw = Some(RawDetail {
        text: "[REDACTED]".to_string(),
        redacted: true,
        truncated: true,
        omitted_reason: None,
    });
    surface.set_option("cand-rev", "alpha", "a.b", obs);
    let ctx = context(source, surface, enabled(), None);
    let mut input = explain_input("a.b");
    input.raw = true;
    let explain = config_explain(&ctx, input).await.unwrap().report;
    let value = &explain.systems[0].observation.as_ref().unwrap().value;
    assert!(matches!(value, ValueRepr::Redacted { .. }));
    assert!(explain.systems[0].raw.as_ref().unwrap().redacted);
    let json = serde_json::to_string(&explain).unwrap();
    assert!(!json.contains("hunter2"));

    // Redactor unavailable fails closed for explain.
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    surface.set_option(
        "cand-rev",
        "alpha",
        "a.b",
        OptionObservation::new(
            ValueRepr::unavailable(reason::REDACTION_UNAVAILABLE),
            vec![def(
                Some("hand.nix"),
                Some(100),
                DefinitionOwner::Hand,
                true,
            )],
        ),
    );
    let ctx = context(source, surface, enabled(), None);
    let error = config_explain(&ctx, explain_input("a.b"))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.secret_redaction_failed");
    assert_eq!(error.exit_code(), 3);
}

#[tokio::test]
async fn check_inventory_and_missing_requested_paths() {
    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    for rev in ["base-rev", "cand-rev"] {
        inventory(&["a.b", "c.d"], rev, &mut surface);
    }
    surface.set_option(
        "base-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(true)),
    );
    surface.set_option(
        "cand-rev",
        "alpha",
        "a.b",
        json_obs(serde_json::json!(false)),
    );
    surface.set_option(
        "base-rev",
        "alpha",
        "c.d",
        json_obs(serde_json::json!(true)),
    );
    surface.set_option(
        "cand-rev",
        "alpha",
        "c.d",
        json_obs(serde_json::json!(true)),
    );
    let ctx = context(source.clone(), surface, enabled(), None);
    let report = config_check(&ctx, check_input(&[])).await.unwrap().report;
    assert_eq!(report.status, CheckStatus::Proven);
    assert_eq!(report.systems[0].changes.len(), 1);
    assert_eq!(
        report.systems[0].changes[0].path.option.segments(),
        &["a".to_string(), "b".to_string()]
    );

    let source = FakeSource::new();
    let mut surface = FakeSurface::new();
    surface.set_option(
        "base-rev",
        "alpha",
        "missing.option",
        OptionObservation::undefined(),
    );
    surface.set_option(
        "cand-rev",
        "alpha",
        "missing.option",
        OptionObservation::undefined(),
    );
    let ctx = context(source, surface, enabled(), None);
    let error = config_check(&ctx, check_input(&["missing.option"]))
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "config.option_not_found");
    assert_eq!(error.exit_code(), 2);
}

#[allow(dead_code)]
fn _unused(
    _: Strength,
    _: ProofReason,
    _: SourceSummary,
    _: &dyn EvaluationPort,
    _: &dyn EvalCachePort,
) {
}

#[tokio::test]
async fn cf4d_check_flag_contract_errors_exit_two_before_evaluation() {
    let ctx = context(FakeSource::new(), FakeSurface::new(), enabled(), None);
    let mut input = check_input(&[]);
    input.brings = true;
    let error = config_check(&ctx, input).await.unwrap_err();
    assert_eq!(error.body.code, "config.brings_requires_full");
    assert_eq!(error.exit_code(), 2);

    let mut input = check_input(&[]);
    input.compare_alternatives = true;
    let error = config_check(&ctx, input).await.unwrap_err();
    assert_eq!(error.body.code, "config.compare_requires_brings");
    assert_eq!(error.exit_code(), 2);
}
