//! Ignored real-Nix end-to-end flow for CFG-5a: Policy v2 config subject,
//! `config_commit` approval bound to `ProposalDigest`, second-uid approval in a
//! private user namespace, signed config-commit audit entry and single-use
//! replay refusal. Run with `--ignored --nocapture`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;

use nod_application::approval::ApprovalService;
use nod_application::config_layer::{ConfigLayerService, FeatureSet};
use nod_application::context::AppContext;
use nod_application::operations::config::{
    config_commit, config_propose, ConfigCommitInput, ConfigProposeInput, ProposeChangeInput,
    ProposeOp,
};
use nod_application::operations::OperationsContext;
use nod_domain::config_intent::ProposeOutcome;
use nod_domain::config_layer::{EvalLimits, RedactionRules};
use nod_domain::config_workspace::InitOutcome;
use nod_domain::errors::NodError;
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::ports::approval_store::{ApprovalError, ApprovalStorePort};
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::config_layer::SurfaceAdapterPort;
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;
use nod_domain::time::now;
use nod_infrastructure::config::policy::load_policy;
use nod_infrastructure::config_layer::{
    AtermDerivationGraph, GitEvidenceStore, GitIntentRepo, GitSourceFetch, InMemoryEvalCache,
    NixCliEvaluation, NixOsSurfaceAdapter,
};
use nod_infrastructure::identity::current_actor;
use nod_infrastructure::state::{PrivateApprovalStore, PrivateAuditStore};

const TEST_NAME: &str = "real_nix_cfg5a_policy_v2_commit_approval_and_audit";
const CHILD_TEST_NAME: &str = "cfg5a_approve_child_helper";

const FLAKE_NIX: &str = r#"{
  description = "cfg5a e2e fixture";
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
    name = "cfg5a-${name}";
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
default = "deny"
approvers = ["uid:1"]

[[rules]]
id = "propose"
actors = ["*"]
capabilities = ["config_propose"]
effect = "allow"
option_paths = ["optBool"]

[[rules]]
id = "commit"
actors = ["*"]
capabilities = ["config_commit"]
effect = "require_approval"
option_paths = ["optBool"]
"#;

struct TestEvaluator;

#[async_trait]
impl EvaluatorPort for TestEvaluator {
    async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
        Ok(vec![HostEntity::new("alpha", "alpha", false)])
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
    git(repo, &["commit", "-qm", "initial cfg5a fixture"]);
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
        .env("NOD_CFG5A_INSIDE_NS", "1")
        .status()
        .unwrap();
    assert!(status.success(), "private-namespace CFG-5a e2e failed");
}

/// Second-uid approval child (invoked through `setpriv` inside the private
/// user namespace).
#[test]
#[ignore = "helper for config_cfg5a_e2e; invoked by the parent test"]
fn cfg5a_approve_child_helper() {
    if std::env::var_os("NOD_CFG5A_CHILD_APPROVE").is_none() {
        return;
    }
    let actor = current_actor();
    assert_eq!(actor.uid, 1, "approver must run as uid 1");
    let state_dir = std::env::var("NOD_CFG5A_STATE_DIR").unwrap();
    let policy_path = std::env::var("NOD_CFG5A_POLICY").unwrap();
    let digest = std::env::var("NOD_CFG5A_DIGEST").unwrap();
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
            Some("config_commit"),
            Some(&digest),
            Some(60),
            None,
            Some(&policy),
            now(),
        ))
        .unwrap();
    println!("CFG5A_UID={}", actor.uid);
    println!("CFG5A_APPROVAL_ID={}", approval.id);
}

async fn run_flow(repo: &Path, state_dir: &Path, policy_path: &Path) {
    let lock_before = std::fs::read(repo.join("flake.lock")).unwrap();
    let service = service();

    // 1. Init layout and anchor the repository.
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

    let policy = PolicySet::from_document(PolicyDocument::from_toml_str(POLICY_TOML).unwrap());
    let approvals = Arc::new(PrivateApprovalStore::new(state_dir));
    let audit: Arc<PrivateAuditStore> = Arc::new(PrivateAuditStore::open(state_dir).unwrap());
    let app = AppContext::new(
        Arc::new(TestEvaluator),
        Arc::new(NoDeployer),
        Arc::new(NoDeployer),
    )
    .with_features(FeatureSet::with_config_layer())
    .with_config_layer(Arc::new(service));
    let requester = current_actor();
    let ctx = OperationsContext::new(Arc::new(app), repo)
        .with_actor(requester.clone())
        .with_policy(Some(Arc::new(policy.clone())))
        .with_approvals(Some(approvals.clone() as Arc<dyn ApprovalStorePort>))
        .with_audit_store(Some(audit.clone() as Arc<dyn AuditStorePort>));

    // 2. Propose an intent under the v2 path allowlist.
    let proposal = config_propose(
        &ctx,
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
            reason: "e2e cfg5a policy v2".into(),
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
    assert!(proposal.report.evidence.recorded);
    let digest = proposal.report.proposal_digest.as_str().to_string();
    let head_before = git_stdout(repo, &["rev-parse", "HEAD"]).trim().to_string();

    // 3. Commit without an approval is refused by the v2 require_approval rule.
    let refused = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some(digest.clone()),
            branch: None,
            message: Some("e2e cfg5a authorized commit".into()),
            reprove: false,
            approval_id: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(refused.body.code, "policy.approval_required");
    assert_eq!(refused.exit_code(), 3);
    assert!(refused
        .body
        .hint
        .as_deref()
        .unwrap_or("")
        .contains("config commit --approval"));
    assert_eq!(git_stdout(repo, &["rev-parse", "HEAD"]).trim(), head_before);
    assert!(!git_stdout(repo, &["status", "--porcelain"])
        .trim()
        .is_empty());

    // 4. Approve as a second local uid (uid 1) in the private namespace.
    let helper_binary =
        std::env::temp_dir().join(format!("cfg5a-approve-helper-{}", std::process::id()));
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
        .env("NOD_CFG5A_CHILD_APPROVE", "1")
        .env("NOD_CFG5A_STATE_DIR", state_dir)
        .env("NOD_CFG5A_POLICY", policy_path)
        .env("NOD_CFG5A_DIGEST", &digest)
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
        stdout.contains("CFG5A_UID=1"),
        "approver did not run as uid 1: {stdout}"
    );
    let approval_id = stdout
        .lines()
        .find_map(|line| line.strip_prefix("CFG5A_APPROVAL_ID="))
        .expect("approval id printed by child")
        .trim()
        .to_string();

    // 5. Commit with the bound approval succeeds and records one audit entry.
    let committed = config_commit(
        &ctx,
        ConfigCommitInput {
            proposal_digest: Some(digest.clone()),
            branch: None,
            message: Some("e2e cfg5a authorized commit".into()),
            reprove: false,
            approval_id: Some(approval_id.clone()),
        },
    )
    .await
    .unwrap();
    assert!(committed.report.restored);
    assert!(committed.report.warnings.is_empty());
    assert_eq!(
        git_stdout(
            repo,
            &["show", "-s", "--format=%s", &committed.report.commit]
        )
        .trim(),
        "e2e cfg5a authorized commit"
    );
    assert!(git_stdout(repo, &["status", "--porcelain"])
        .trim()
        .is_empty());
    assert_eq!(std::fs::read(repo.join("flake.lock")).unwrap(), lock_before);

    let entries = AuditStorePort::entries(audit.as_ref(), None, None)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = &entries[0];
    assert_eq!(entry.operation.as_str(), "config");
    assert_eq!(entry.outcome, "committed");
    assert_eq!(entry.capability.as_deref(), Some("config_commit"));
    assert_eq!(entry.approval_id.as_deref(), Some(approval_id.as_str()));
    assert_eq!(
        entry.revision.as_deref(),
        Some(committed.report.commit.as_str())
    );
    let detail = entry.detail.as_deref().expect("audit detail");
    assert!(detail.len() <= 4096);
    let detail: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(detail["proposal_digest"], digest);
    assert_eq!(detail["surface"], "nixos");
    assert_eq!(detail["systems"], serde_json::json!(["alpha"]));
    assert_eq!(detail["paths"], serde_json::json!(["optBool"]));

    // 6. Replaying the consumed approval is refused with `used`.
    let approval_service = ApprovalService::new(approvals);
    let error = approval_service
        .consume(
            &requester,
            uuid::Uuid::parse_str(&approval_id).unwrap(),
            "config_commit",
            Some(&digest),
            Some(&policy),
            now(),
        )
        .await
        .unwrap_err();
    assert_eq!(error, ApprovalError::Used);
}

#[tokio::test]
#[ignore = "requires a working Nix installation and a private user namespace"]
async fn real_nix_cfg5a_policy_v2_commit_approval_and_audit() {
    if std::env::var_os("NOD_CFG5A_INSIDE_NS").is_none() {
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
