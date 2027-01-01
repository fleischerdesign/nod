//! Compatibility fixtures for private target state written by release 7.2.1.
//!
//! The compatibility promise (ADR-099) says release N must never write state
//! that release N-1 cannot read. Existing private JSON documents reject
//! unknown fields and other schema versions, so the writer of an unchanged
//! schema must emit only fields the previous release already knew. Adding a
//! field or enum value to one of these documents therefore requires a new
//! file or a two-release schema bump; this test fails when a schema drifts
//! without one.
//!
//! Regenerate the fixtures only when a schema is deliberately bumped (two
//! releases) or a new private document is introduced with its own first
//! schema version.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use nod::domain::ports::agent_store::AgentCredentialStorePort;
use nod::domain::ports::approval_store::ApprovalAdminPort;
use nod::domain::ports::authority::AuthorityStateStorePort;
use nod::domain::ports::build::BuildBuilderStatePort;
use nod::domain::ports::enrollment::EnrollmentRegistryStorePort;
use nod::domain::ports::identity::{IdentityStateStorePort, OperationJournalPort};
use nod::domain::ports::local_rollback::LocalRollbackStatePort;
use nod::domain::ports::policy_loader::PlatformPolicyStorePort;
use nod::domain::ports::pull_permit::PullPermitStatePort;
use nod::domain::ports::release_authorization::ReleaseAuthorizationStatePort;
use nod::infrastructure::build::PrivateBuildBuilderStateStore;
use nod::infrastructure::identity_store::{FileIdentityStateStore, FileOperationJournalStore};
use nod::infrastructure::state::{
    FileAgentCredentialStore, FileEnrollmentRegistryStore, PrivateApprovalStore,
    PrivateAuthorityStore, PrivateLocalRollbackStore, PrivatePlatformPolicyStore,
    PrivatePullPermitStore, PrivateReleaseAuthorizationStore,
};
use nod::node::daemon::EnrollmentPendingState;

const COORDINATOR: &str = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
const TENANT: &str = "acme";
const TRUST_DOMAIN: &str = "default";

fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("state-7.2.1")
}

fn fixture_value(relative: &str) -> Value {
    let path = fixtures_root().join(relative);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("missing fixture {}: {error}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("fixture {} is not JSON: {error}", path.display()))
}

/// Collects object key paths, normalizing array indexes to `[]`.
fn key_paths(value: &Value, prefix: &str, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                out.insert(path.clone());
                key_paths(child, &path, out);
            }
        }
        Value::Array(items) => {
            let path = format!("{prefix}[]");
            for item in items {
                key_paths(item, &path, out);
            }
        }
        _ => {}
    }
}

/// Asserts every key path in `written` also exists in the fixture.
fn assert_only_fixture_fields(written: &Value, fixture: &Value, label: &str) {
    let mut written_paths = BTreeSet::new();
    key_paths(written, "", &mut written_paths);
    let mut fixture_paths = BTreeSet::new();
    key_paths(fixture, "", &mut fixture_paths);
    let new_paths: Vec<&String> = written_paths.difference(&fixture_paths).collect();
    assert!(
        new_paths.is_empty(),
        "{label}: writer emitted field(s) absent from the 7.2.1 fixture (rollback-safe state requires a new file or two-release schema bump): {new_paths:?}\nwritten: {written}\nfixture: {fixture}"
    );
}

fn copy_fixture_to_state(relative: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("private").join(relative);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::copy(fixtures_root().join(relative), &target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    dir
}

#[tokio::test]
async fn every_private_fixture_is_covered() {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else if path.extension().and_then(|value| value.to_str()) == Some("json") {
                out.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut found = Vec::new();
    walk(&fixtures_root(), &fixtures_root(), &mut found);
    found.sort();
    let mut expected = vec![
        "agents.json",
        "approvals.json",
        "authority-state.json",
        "build/state.json",
        "enrollment-pending.json",
        "enrollment-registry.json",
        "identity-state.json",
        "operation-journal.json",
        "platform-policy.json",
        "pull-local-rollback.json",
        "pull-permits.json",
        "release-authorizations.json",
    ];
    expected.sort();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn agents_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("agents.json");
    let store = FileAgentCredentialStore::new(dir.path());
    let credentials = store.list().await.unwrap();
    assert_eq!(credentials.len(), 1);
    let written = serde_json::to_value(&credentials).unwrap();
    let fixture = fixture_value("agents.json");
    assert_only_fixture_fields(&written, &fixture["credentials"], "agents.json");

    // Rewriting through the store keeps the same top-level fields.
    let issued = store.add("second", Some("root")).await.unwrap();
    assert_eq!(issued.credential.agent, "second");
    let raw: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("private/agents.json")).unwrap())
            .unwrap();
    let mut written_paths = BTreeSet::new();
    key_paths(&raw, "", &mut written_paths);
    let mut fixture_paths = BTreeSet::new();
    key_paths(&fixture, "", &mut fixture_paths);
    for path in &written_paths {
        if path.starts_with("credentials[].") {
            assert!(
                fixture_paths.contains(path),
                "agents.json writer added credential field {path}"
            );
        }
    }
}

#[tokio::test]
async fn approvals_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("approvals.json");
    let store = PrivateApprovalStore::new(dir.path());
    let snapshot = store.snapshot().await.unwrap();
    assert_eq!(snapshot.approvals.len(), 1);
    assert_eq!(snapshot.requests.len(), 1);
    let written = serde_json::to_value(&snapshot).unwrap();
    let fixture = fixture_value("approvals.json");
    assert_only_fixture_fields(&written, &fixture, "approvals.json");
}

#[test]
fn authority_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("authority-state.json");
    let store = PrivateAuthorityStore::new(dir.path());
    let state = store.load().unwrap();
    assert_eq!(state.authority_epoch, 3);
    store.save(&state).unwrap();
    let written: Value =
        serde_json::from_slice(&fs::read(dir.path().join("private/authority-state.json")).unwrap())
            .unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("authority-state.json"),
        "authority-state.json",
    );
}

#[test]
fn platform_policy_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("platform-policy.json");
    let store = PrivatePlatformPolicyStore::new(dir.path());
    let layer = store.load().unwrap().unwrap();
    assert_eq!(layer.version, 2);
    store.save(&layer).unwrap();
    let written: Value =
        serde_json::from_slice(&fs::read(dir.path().join("private/platform-policy.json")).unwrap())
            .unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("platform-policy.json"),
        "platform-policy.json",
    );
}

#[tokio::test]
async fn pull_permit_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("pull-permits.json");
    let store = PrivatePullPermitStore::new(dir.path());
    let state = store.load().await.unwrap().unwrap();
    assert_eq!(state.schema_version, 2);
    assert_eq!(state.executed_permit_ids, vec!["p-1".to_string()]);
    store.save(&state).await.unwrap();
    let written: Value =
        serde_json::from_slice(&fs::read(dir.path().join("private/pull-permits.json")).unwrap())
            .unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("pull-permits.json"),
        "pull-permits.json",
    );

    // Unknown fields stay rejected fail-closed.
    let mut corrupt = fixture_value("pull-permits.json");
    corrupt["unexpected"] = Value::Bool(true);
    fs::write(
        dir.path().join("private/pull-permits.json"),
        serde_json::to_vec(&corrupt).unwrap(),
    )
    .unwrap();
    let error = store.load().await.unwrap_err();
    assert!(
        matches!(&error, nod::domain::errors::NodError::GitOps { code, .. } if code == "gitops.pull_state_invalid"),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn local_rollback_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("pull-local-rollback.json");
    let store = PrivateLocalRollbackStore::new(dir.path());
    let state = store.load().await.unwrap().unwrap();
    assert_eq!(state.schema_version, 1);
    assert!(state.is_quarantined("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target"));
    store.save(&state).await.unwrap();
    let written: Value = serde_json::from_slice(
        &fs::read(dir.path().join("private/pull-local-rollback.json")).unwrap(),
    )
    .unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("pull-local-rollback.json"),
        "pull-local-rollback.json",
    );

    // Unknown fields stay rejected fail-closed.
    let mut corrupt = fixture_value("pull-local-rollback.json");
    corrupt["unexpected"] = Value::Bool(true);
    fs::write(
        dir.path().join("private/pull-local-rollback.json"),
        serde_json::to_vec(&corrupt).unwrap(),
    )
    .unwrap();
    let error = store.load().await.unwrap_err();
    assert!(
        matches!(&error, nod::domain::errors::NodError::GitOps { code, .. } if code == "gitops.local_rollback_state_invalid"),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn release_authorization_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("release-authorizations.json");
    let store = PrivateReleaseAuthorizationStore::new(dir.path());
    let state = store.load().await.unwrap().unwrap();
    assert_eq!(state.schema_version, 1);
    store.save(&state).await.unwrap();
    let written: Value = serde_json::from_slice(
        &fs::read(dir.path().join("private/release-authorizations.json")).unwrap(),
    )
    .unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("release-authorizations.json"),
        "release-authorizations.json",
    );
}

#[test]
fn identity_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("identity-state.json");
    let store = FileIdentityStateStore::for_state(dir.path());
    let state = store.load().unwrap();
    assert!(state
        .enrollment
        .is_active(&nod::domain::identity::NodeId::parse_hex(COORDINATOR).unwrap()));
    store.save(&state).unwrap();
    let written: Value =
        serde_json::from_slice(&fs::read(dir.path().join("private/identity-state.json")).unwrap())
            .unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("identity-state.json"),
        "identity-state.json",
    );
}

#[test]
fn operation_journal_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("operation-journal.json");
    let store = FileOperationJournalStore::for_state(dir.path());
    let journal = store.load().unwrap();
    assert_eq!(journal.len(), 1);
    store.save(&journal).unwrap();
    let written: Value = serde_json::from_slice(
        &fs::read(dir.path().join("private/operation-journal.json")).unwrap(),
    )
    .unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("operation-journal.json"),
        "operation-journal.json",
    );
}

#[test]
fn enrollment_registry_fixture_parses_and_serialization_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("enrollment-registry.json");
    let coordinator = nod::domain::identity::NodeId::parse_hex(COORDINATOR).unwrap();
    let store = FileEnrollmentRegistryStore::new(dir.path(), coordinator, TENANT, TRUST_DOMAIN);
    let document = store.load().unwrap();
    assert_eq!(document.schema_version, 1);
    let written = serde_json::to_value(&document).unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("enrollment-registry.json"),
        "enrollment-registry.json",
    );
}

#[test]
fn enrollment_pending_fixture_parses_and_serialization_emits_only_previous_fields() {
    let fixture = fixture_value("enrollment-pending.json");
    let pending: EnrollmentPendingState = serde_json::from_value(fixture.clone()).unwrap();
    assert_eq!(pending.schema_version, 1);
    assert_eq!(pending.display_code.as_str(), "ABCDEF");
    let written = serde_json::to_value(&pending).unwrap();
    assert_only_fixture_fields(&written, &fixture, "enrollment-pending.json");
}

#[tokio::test]
async fn build_builder_state_fixture_parses_and_writer_emits_only_previous_fields() {
    let dir = copy_fixture_to_state("build/state.json");
    let store = PrivateBuildBuilderStateStore::new(dir.path());
    let state = store.load().await.unwrap().unwrap();
    assert_eq!(state.schema_version, 2);
    store.save(&state).await.unwrap();
    let written: Value =
        serde_json::from_slice(&fs::read(dir.path().join("private/build/state.json")).unwrap())
            .unwrap();
    assert_only_fixture_fields(
        &written,
        &fixture_value("build/state.json"),
        "build/state.json",
    );
}
