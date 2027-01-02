//! Ignored real-Nix end-to-end flow for CFG-5b-1: apply-side Policy v2
//! subject from the config gate, one deploy approval bound to the GitOps plan
//! hash, second-uid approval in a private user namespace, governed apply audit
//! entry and single-use replay refusal. Run with `--ignored --nocapture`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use nod_application::approval::ApprovalService;
use nod_application::config_layer::{ConfigLayerService, FeatureSet};
use nod_application::context::AppContext;
use nod_application::operations::config::{
    config_commit, config_propose, ConfigCommitInput, ConfigProposeInput, ProposeChangeInput,
    ProposeOp,
};
use nod_application::operations::fleet::{
    deploy_apply, fleet_plan, DeployApplyInput, FleetPlanInput,
};
use nod_application::operations::{OperationsContext, TargetScope};
use nod_application::use_cases::gate_config::{self, GateRequest};
use nod_domain::closure::{ClosureRequest, DeclaredClosure, TargetResult};
use nod_domain::config::{FleetDefaults, HostOverrides};
use nod_domain::config_intent::ProposeOutcome;
use nod_domain::config_layer::{ConfigApplyGate, EvalLimits, RedactionRules};
use nod_domain::config_workspace::InitOutcome;
use nod_domain::control::ScopeSummary;
use nod_domain::errors::NodError;
use nod_domain::gitops::{
    GitOpsAuthority, GitOpsPlan, GitOpsSource, GitOpsWaves, SourceSnapshot,
    GITOPS_PLAN_SCHEMA_VERSION,
};
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::health::DeploymentReport;
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::ports::approval_store::ApprovalError;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::config_layer::SurfaceAdapterPort;
use nod_domain::ports::config_store::ConfigStorePort;
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;
use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
use nod_domain::rollout::{GitOpsRolloutPhase, GitOpsRolloutState};
use nod_domain::time::{from_unix_secs, now};
use nod_infrastructure::config::policy::load_policy;
use nod_infrastructure::config_layer::{
    AtermDerivationGraph, GitEvidenceStore, GitIntentRepo, GitSourceFetch, InMemoryEvalCache,
    NixCliEvaluation, NixOsSurfaceAdapter,
};
use nod_infrastructure::identity::current_actor;
use nod_infrastructure::state::{PrivateApprovalStore, PrivateAuditStore};

const TEST_NAME: &str = "real_nix_cfg5b_policy_v2_apply_approval_and_audit";
const CHILD_TEST_NAME: &str = "cfg5b_approve_child_helper";

const FLAKE_NIX: &str = r#"{
  description = "cfg5b e2e fixture";
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
      hosts = import ./hosts.nix;
      mkSystem = import ./lib/mk-system.nix;
    in {
      nixosConfigurations = builtins.mapAttrs
        (name: host: mkSystem { inherit lib name host; })
        hosts;
    };
}
"#;

const HOSTS_NIX: &str = r#"{
  alpha = { };
}
"#;

const OPTIONS_NIX: &str = r#"{ lib, config, name, ... }: {
  options.optBool = lib.mkOption { type = lib.types.bool; default = false; };
  options.system.build.toplevel = lib.mkOption { type = lib.types.unspecified; };
  config.system.build.toplevel = builtins.derivation {
    name = "cfg5b-${name}";
    system = "x86_64-linux";
    builder = "/bin/sh";
    args = [ "-c" "touch $out" ];
    summary = builtins.toJSON { optBool = config.optBool; };
  };
}
"#;

const BUILDER_UNANCHORED: &str = r#"{ lib, name, host }:
lib.evalModules {
  specialArgs = { inherit name host; };
  modules = [ ./options.nix ];
}
"#;

const BUILDER_ANCHORED: &str = r#"{ lib, name, host }:
lib.evalModules {
  specialArgs = { inherit name host; };
  modules = [
    ./options.nix
    (import ../nod/loader.nix { system = name; })
  ];
}
"#;

const POLICY_TOML: &str = r#"version = 2
default = "allow"
approvers = ["uid:1"]

[[rules]]
id = "apply-optbool-approval"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "require_approval"
option_paths = ["optBool"]
"#;

struct TestEvaluator {
    revision: String,
    drv_path: String,
    out_path: String,
}

#[async_trait]
impl EvaluatorPort for TestEvaluator {
    async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
        let mut host = HostEntity::new("alpha", "alpha", true);
        host.tags = vec!["edge".into()];
        host.roles = vec!["server".into()];
        Ok(vec![host])
    }

    async fn build_toplevel<'a>(
        &self,
        _: &Path,
        _: &str,
        _: Option<String>,
        _: Option<&'a BuilderHost>,
        _: bool,
    ) -> Result<PathBuf, NodError> {
        Ok(PathBuf::from(&self.out_path))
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
                    drv_path: PathBuf::from(&self.drv_path),
                    out_path: PathBuf::from(&self.out_path),
                }),
            })
            .collect())
    }

    async fn resolve_source_snapshot(&self, _: &Path, _: &str) -> Result<SourceSnapshot, NodError> {
        Ok(SourceSnapshot {
            revision: self.revision.clone(),
            source_path: PathBuf::from("/tmp/cfg5b-source"),
            digest: Some("sha256-cfg5b-source".into()),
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

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn service() -> ConfigLayerService {
    let limits = EvalLimits::default();
    let evaluation = Arc::new(
        NixCliEvaluation::new(
            limits.clone(),
            Some(RedactionRules::default()),
            "nod/intents",
        )
        .with_binary("nix"),
    );
    let adapter: Arc<dyn SurfaceAdapterPort> = Arc::new(
        NixOsSurfaceAdapter::new(evaluation).with_cache(Arc::new(InMemoryEvalCache::new())),
    );
    let source_fetch = Arc::new(GitSourceFetch::new("nod/intents"));
    let intent_repo = Arc::new(GitIntentRepo::new("nod/intents"));
    let evidence_store = Arc::new(GitEvidenceStore::new());
    ConfigLayerService::new(source_fetch, vec![adapter], "nod/intents", limits)
        .with_intent_repo(intent_repo)
        .with_evidence_store(evidence_store)
        .with_derivation_graph(Arc::new(AtermDerivationGraph::new()))
        .with_redaction_rules(RedactionRules::default())
}

fn write_fixture(repo: &Path) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.name", "Test User"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    std::fs::copy(root.join("flake.lock"), repo.join("flake.lock")).unwrap();
    std::fs::write(repo.join("flake.nix"), FLAKE_NIX).unwrap();
    std::fs::write(repo.join("hosts.nix"), HOSTS_NIX).unwrap();
    std::fs::create_dir_all(repo.join("lib")).unwrap();
    std::fs::write(repo.join("lib/options.nix"), OPTIONS_NIX).unwrap();
    std::fs::write(repo.join("lib/mk-system.nix"), BUILDER_UNANCHORED).unwrap();
    std::fs::write(repo.join(".nod.toml"), "[config_layer]\nenabled = true\n").unwrap();
    git(
        repo,
        &[
            "add",
            "flake.nix",
            "flake.lock",
            "hosts.nix",
            "lib",
            ".nod.toml",
        ],
    );
    git(repo, &["commit", "-qm", "initial cfg5b fixture"]);
}

fn subordinate_uid() -> Option<u32> {
    let user = Command::new("id")
        .arg("-un")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())?;
    let subuid = std::fs::read_to_string("/etc/subuid").ok()?;
    for line in subuid.lines() {
        let mut fields = line.split(':');
        if fields.next() == Some(user.as_str()) {
            return fields.next()?.parse().ok();
        }
    }
    None
}

fn reexec_in_private_namespace() {
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let subuid = subordinate_uid().expect("current user needs an /etc/subuid range");
    let exe = std::env::current_exe().unwrap();
    let status = Command::new("unshare")
        .arg("--user")
        .arg(format!("--map-users=0:{uid}:1"))
        .arg(format!("--map-users=1:{subuid}:1"))
        .arg(format!("--map-groups=0:{gid}:1"))
        .arg(&exe)
        .args(["--ignored", "--exact", TEST_NAME, "--nocapture"])
        .env("NOD_CFG5B_INSIDE_NS", "1")
        .status()
        .unwrap();
    assert!(status.success(), "private-namespace CFG-5b e2e failed");
}

/// Second-uid deploy approval child (invoked through `setpriv` inside the
/// private user namespace).
#[test]
#[ignore = "helper for config_cfg5b_e2e; invoked by the parent test"]
fn cfg5b_approve_child_helper() {
    if std::env::var_os("NOD_CFG5B_CHILD_APPROVE").is_none() {
        return;
    }
    let actor = current_actor();
    assert_eq!(actor.uid, 1, "approver must run as uid 1");
    let state_dir = std::env::var("NOD_CFG5B_STATE_DIR").unwrap();
    let policy_path = std::env::var("NOD_CFG5B_POLICY").unwrap();
    let plan_hash = std::env::var("NOD_CFG5B_PLAN_HASH").unwrap();
    let policy = PolicySet::from_document(load_policy(Path::new(&policy_path)).unwrap());
    let store = Arc::new(PrivateApprovalStore::new(&state_dir));
    let service = ApprovalService::new(store);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let approval = runtime
        .block_on(service.create(
            &actor,
            Some("deploy_apply"),
            Some(&plan_hash),
            Some(60),
            None,
            Some(&policy),
            now(),
        ))
        .unwrap();
    println!("CFG5B_UID={}", actor.uid);
    println!("CFG5B_APPROVAL_ID={}", approval.id);
}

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

async fn run_flow(repo: &Path, state_dir: &Path, policy_path: &Path) {
    let lock_before = std::fs::read(repo.join("flake.lock")).unwrap();
    let service = Arc::new(service());

    // 1. Init layout and anchor the repository (base commit).
    let init = nod_application::use_cases::init_config::execute(
        &service,
        nod_application::use_cases::init_config::InitRequest {
            repo: repo.to_path_buf(),
            verify: false,
            base: None,
            dry_run: false,
            upgrade: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(init.outcome, InitOutcome::Kept, "{init:?}");
    std::fs::write(repo.join("lib/mk-system.nix"), BUILDER_ANCHORED).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "adopt nod layout and anchor"]);
    let base_commit = git_stdout(repo, &["rev-parse", "HEAD"]).trim().to_string();

    let policy = PolicySet::from_document(PolicyDocument::from_toml_str(POLICY_TOML).unwrap());
    let approvals = Arc::new(PrivateApprovalStore::new(state_dir));
    let audit: Arc<PrivateAuditStore> = Arc::new(PrivateAuditStore::open(state_dir).unwrap());
    let requester = current_actor();

    // 2. Propose and commit an intent change under Policy v2 (default allow).
    let config_app = AppContext::new(
        Arc::new(TestEvaluator {
            revision: base_commit.clone(),
            drv_path: "/nix/store/unused.drv".into(),
            out_path: "/nix/store/unused".into(),
        }),
        Arc::new(CountingDeployer {
            deployments: Arc::new(AtomicUsize::new(0)),
        }),
        Arc::new(CountingDeployer {
            deployments: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .with_features(FeatureSet::with_config_layer())
    .with_config_layer(service.clone())
    .with_audit_store(audit.clone() as Arc<dyn AuditStorePort>);
    let config_ctx = OperationsContext::new(Arc::new(config_app), repo)
        .with_actor(requester.clone())
        .with_policy(Some(Arc::new(policy.clone())))
        .with_approvals(Some(approvals.clone()))
        .with_audit_store(Some(audit.clone() as Arc<dyn AuditStorePort>));
    let proposal = config_propose(
        &config_ctx,
        ConfigProposeInput {
            changes: vec![ProposeChangeInput {
                op: ProposeOp::Set,
                path: vec!["optBool".into()],
                value: Some(serde_json::json!({"kind": "literal", "data": true})),
                systems: vec!["alpha".into()],
                id: None,
                order: None,
                selector: None,
                module: None,
                elements: None,
                keys: None,
                freeze: false,
                confirm_fallout: false,
            }],
            reason: "e2e cfg5b apply gate change".into(),
            dry_run: false,
            surface: None,
            undo: None,
            refresh: Vec::new(),
            brings: false,
            compare_alternatives: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(proposal.report.outcome, ProposeOutcome::Kept);
    let digest = proposal.report.proposal_digest.as_str().to_string();
    let committed = config_commit(
        &config_ctx,
        ConfigCommitInput {
            proposal_digest: Some(digest),
            branch: None,
            message: Some("e2e cfg5b intent change".into()),
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap();
    let revision_commit = committed.report.commit.clone();

    // 3. Prove the revision with config_gate (plan binding source).
    let gate = gate_config::execute(
        &service,
        GateRequest {
            repo: repo.to_path_buf(),
            base: base_commit.clone(),
            revision: Some(revision_commit.clone()),
            accept_cross_system: Vec::new(),
            accept_drift: false,
            actor: "user:e2e".into(),
            inventory: None,
        },
    )
    .await
    .unwrap();
    assert!(
        gate.decision.satisfied,
        "gate blocking: {:?}",
        gate.decision.blocking
    );
    assert!(gate.recorded);
    let gate_digest = gate.gate_digest.clone().expect("gate digest");
    let drv_path = gate
        .systems
        .iter()
        .find(|system| system.system == "alpha")
        .and_then(|system| system.drv_path.clone())
        .expect("gate drv path for alpha");
    let out_path = "/nix/store/cfg5b-out".to_string();
    let deployments = Arc::new(AtomicUsize::new(0));

    // 4. Governed apply context with apply gate required, completed rollout
    //    baseline at base_commit and Policy v2 approvers uid:1.
    let rollout = Arc::new(MemoryRolloutStore {
        state: Mutex::new(Some(completed_rollout(&base_commit))),
    });
    let app = AppContext::new(
        Arc::new(TestEvaluator {
            revision: revision_commit.clone(),
            drv_path,
            out_path,
        }),
        Arc::new(CountingDeployer {
            deployments: deployments.clone(),
        }),
        Arc::new(CountingDeployer {
            deployments: deployments.clone(),
        }),
    )
    .with_features(FeatureSet::with_config_layer())
    .with_config_layer(service)
    .with_config_store(Arc::new(FakeConfigStore))
    .with_config_apply_gate(ConfigApplyGate::Required)
    .with_gitops_rollout(rollout)
    .with_audit_store(audit.clone() as Arc<dyn AuditStorePort>)
    .with_actor(requester.clone());
    let ctx = OperationsContext::new(Arc::new(app), repo)
        .with_actor(requester.clone())
        .with_policy(Some(Arc::new(policy.clone())))
        .with_approvals(Some(approvals.clone()))
        .with_audit_store(Some(audit.clone() as Arc<dyn AuditStorePort>));

    let plan = fleet_plan(
        &ctx,
        FleetPlanInput {
            scope: TargetScope::from_host("alpha"),
            action: None,
        },
    )
    .await
    .unwrap();
    let plan_hash = plan.plan_hash.clone();
    assert!(plan_hash.starts_with("sha256:"));
    let gitops = plan.gitops_plan.expect("gitops plan");
    let binding = gitops.config_gate.expect("config gate binding");
    assert_eq!(binding.gate_digest, gate_digest);
    assert_eq!(binding.base_revision, base_commit);
    assert_eq!(binding.revision, revision_commit);
    assert!(!binding.base_unverified);

    // 5. Apply without approval is refused by the restricted v2 rule.
    let refused = deploy_apply(&ctx, deploy_input(None, None))
        .await
        .unwrap_err();
    assert_eq!(refused.body.code, "policy.approval_required");
    assert_eq!(refused.exit_code(), 3);
    assert_eq!(deployments.load(Ordering::SeqCst), 0);

    // 6. Approve as uid 1 in the private namespace, bound to the plan hash.
    let helper_binary =
        std::env::temp_dir().join(format!("cfg5b-approve-helper-{}", std::process::id()));
    std::fs::copy(std::env::current_exe().unwrap(), &helper_binary).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper_binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = Command::new("setpriv")
        .args([
            "--reuid=1",
            "--regid=0",
            "--keep-groups",
            "--inh-caps",
            "+dac_override,+dac_read_search",
            "--ambient-caps",
            "+dac_override,+dac_read_search",
        ])
        .arg(&helper_binary)
        .args(["--ignored", "--exact", CHILD_TEST_NAME, "--nocapture"])
        .env("NOD_CFG5B_CHILD_APPROVE", "1")
        .env("NOD_CFG5B_STATE_DIR", state_dir)
        .env("NOD_CFG5B_POLICY", policy_path)
        .env("NOD_CFG5B_PLAN_HASH", &plan_hash)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&helper_binary);
    assert!(
        output.status.success(),
        "approval helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("CFG5B_UID=1"),
        "approver did not run as uid 1: {stdout}"
    );
    let approval_id = stdout
        .lines()
        .find_map(|line| line.strip_prefix("CFG5B_APPROVAL_ID="))
        .expect("approval id printed by child")
        .trim()
        .to_string();

    // 7. Apply with the plan-bound approval succeeds.
    let applied = deploy_apply(
        &ctx,
        deploy_input(Some(plan_hash.clone()), Some(approval_id.clone())),
    )
    .await
    .unwrap();
    assert_eq!(applied.outcomes.len(), 1);
    assert_eq!(applied.outcomes[0].host, "alpha");
    assert!(applied.outcomes[0].ok);
    assert_eq!(deployments.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(repo.join("flake.lock")).unwrap(), lock_before);

    // 8. One signed apply audit entry in the existing v5 format.
    let entries = AuditStorePort::entries(audit.as_ref(), None, None)
        .await
        .unwrap();
    let entry = entries
        .iter()
        .find(|entry| {
            entry.operation.as_str() == "config"
                && entry.capability.as_deref() == Some("deploy_apply")
        })
        .expect("governed apply audit entry");
    assert_eq!(entry.version, Some(5));
    assert!(entry.hash.is_some());
    assert!(entry.signature.is_some());
    assert_eq!(entry.outcome, "applied");
    assert_eq!(entry.host, "local");
    assert_eq!(entry.revision.as_deref(), Some(revision_commit.as_str()));
    assert_eq!(entry.approval_id.as_deref(), Some(approval_id.as_str()));
    assert_eq!(
        entry.run_id.as_ref().map(|run| run.as_str()),
        Some(applied.run_id.as_str())
    );
    let detail = entry.detail.as_deref().expect("apply audit detail");
    assert!(detail.len() <= 4096);
    let detail: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(detail["gate_digest"], gate_digest);
    assert_eq!(detail["plan_hash"], plan_hash);
    assert_eq!(detail["base_revision"], base_commit);
    assert_eq!(detail["revision"], revision_commit);
    assert_eq!(detail["intent_set_digest"], gate.intent_set_digest);
    assert_eq!(
        detail["changed_ids"],
        serde_json::to_value(&gate.changed_ids).unwrap()
    );
    assert_eq!(detail["surface"], "nixos");
    assert_eq!(detail["systems"], serde_json::json!(["alpha"]));
    assert_eq!(detail["paths"], serde_json::json!(["optBool"]));
    assert_eq!(detail["subject_basis"], "delta");
    assert_eq!(detail["truncated"], false);
    let verification = audit.verify_entries().unwrap();
    assert!(verification.valid, "{verification:?}");

    // 9. Replaying the consumed approval is refused with `used`.
    let approval_service = ApprovalService::new(approvals);
    let error = approval_service
        .consume(
            &requester,
            uuid::Uuid::parse_str(&approval_id).unwrap(),
            "deploy_apply",
            Some(&plan_hash),
            Some(&policy),
            now(),
        )
        .await
        .unwrap_err();
    assert_eq!(error, ApprovalError::Used);
}

#[tokio::test]
#[ignore = "requires a working Nix installation and a private user namespace"]
async fn real_nix_cfg5b_policy_v2_apply_approval_and_audit() {
    if std::env::var_os("NOD_CFG5B_INSIDE_NS").is_none() {
        reexec_in_private_namespace();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    write_fixture(&repo);
    let state_dir = dir.path().join("state");
    let policy_path = dir.path().join("policy.toml");
    std::fs::write(&policy_path, POLICY_TOML).unwrap();
    run_flow(&repo, &state_dir, &policy_path).await;
}
