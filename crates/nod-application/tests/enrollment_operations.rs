//! Operator surface tests: catalog operations, policy/approval enforcement,
//! CLI-style token output, audit/events secret isolation and schema counts.

use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nod_application::catalog::CapabilityId;
use nod_application::contract::Envelope;
use nod_application::enrollment::EnrollmentService;
use nod_application::operations::dispatch::execute_capability;
use nod_application::operations::OperationsContext;
use nod_domain::actor::Actor;
use nod_domain::audit::AuditEntry;
use nod_domain::enrollment::{EnrollmentError, EnrollmentRegistryDocument, EnrollmentTokenV1};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::governance::{PolicyDocument, PolicyEffect, PolicyRule, PolicySet};
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::node_config::CoordinatorEnrollmentConfig;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::enrollment::EnrollmentRegistryStorePort;
use nod_domain::ports::events::EventSink;
use serde_json::json;

#[derive(Debug)]
struct MemoryStore {
    coordinator: NodeId,
    document: Mutex<Option<EnrollmentRegistryDocument>>,
}

impl MemoryStore {
    fn empty_document(&self) -> EnrollmentRegistryDocument {
        EnrollmentRegistryDocument::new(self.coordinator, "acme".into(), "default".into())
    }
}

impl EnrollmentRegistryStorePort for MemoryStore {
    fn load(&self) -> Result<EnrollmentRegistryDocument, NodError> {
        let guard = self.document.lock().unwrap();
        Ok(guard.clone().unwrap_or_else(|| self.empty_document()))
    }

    fn transact(
        &self,
        operation: &mut dyn FnMut(&mut EnrollmentRegistryDocument) -> Result<(), NodError>,
    ) -> Result<(), NodError> {
        let mut guard = self.document.lock().unwrap();
        let mut current = guard.clone().unwrap_or_else(|| self.empty_document());
        operation(&mut current)?;
        *guard = Some(current);
        Ok(())
    }
}

#[derive(Default)]
struct RecordingAudit {
    entries: Mutex<Vec<AuditEntry>>,
}

#[async_trait]
impl AuditStorePort for RecordingAudit {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        self.entries.lock().unwrap().push(entry);
        Ok(())
    }

    async fn entries(
        &self,
        _host: Option<String>,
        _limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        Ok(self.entries.lock().unwrap().clone())
    }
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<Event>>,
}

impl EventSink for RecordingSink {
    fn emit(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

fn actor() -> Actor {
    Actor {
        uid: 1000,
        user: "alice".into(),
        groups: Vec::new(),
        agent: None,
    }
}

struct Harness {
    ctx: OperationsContext,
    audit: Arc<RecordingAudit>,
    sink: Arc<RecordingSink>,
    store: Arc<MemoryStore>,
    coordinator: Arc<NodeKeypair>,
}

fn harness(policy: Option<PolicySet>) -> Harness {
    let coordinator = Arc::new(NodeKeypair::from_secret_bytes([31; 32]));
    let document =
        EnrollmentRegistryDocument::new(coordinator.node_id(), "acme".into(), "default".into());
    let store = Arc::new(MemoryStore {
        coordinator: coordinator.node_id(),
        document: Mutex::new(Some(document)),
    });
    let audit = Arc::new(RecordingAudit::default());
    let sink = Arc::new(RecordingSink::default());
    let service = EnrollmentService::new(
        coordinator.clone(),
        CoordinatorEnrollmentConfig {
            enabled: true,
            ..Default::default()
        },
        "acme",
        "default",
        store.clone(),
        Some(audit.clone()),
        Some(sink.clone()),
    )
    .unwrap();
    let mut ctx = OperationsContext::bare("/flake")
        .with_actor(actor())
        .with_policy(policy.map(Arc::new))
        .with_enrollment_service(Some(Arc::new(service)))
        .with_audit_store(Some(audit.clone()));
    if ctx.audit_store_opt().is_none() {
        ctx = ctx.with_audit_store(Some(audit.clone()));
    }
    Harness {
        ctx,
        audit,
        sink,
        store,
        coordinator,
    }
}

#[tokio::test]
async fn catalog_operations_issue_list_status_and_secret_isolation() {
    let harness = harness(None);
    let issued = execute_capability(
        CapabilityId::EnrollmentTokenIssue,
        &harness.ctx,
        json!({"kind": "single-device", "ttl_secs": 600}),
    )
    .await
    .unwrap();
    let token: EnrollmentTokenV1 =
        serde_json::from_value(issued["token"].clone()).expect("credential is present");
    token
        .verify(&harness.coordinator.node_id(), nod_domain::time::now())
        .unwrap();
    assert!(issued["token_out"].is_null());
    assert_eq!(issued["summary"]["kind"], "single_device");
    let envelope = Envelope::success("enrollment_token_issue", &issued);
    let envelope_json = serde_json::to_string(&envelope).unwrap();
    // Envelope sanitisation must keep the one allowed credential return.
    assert!(envelope_json.contains(&token.signature.to_hex()));

    let secret_parts = [token.signature.to_hex(), token.nonce.to_hex()];
    let listed = execute_capability(CapabilityId::EnrollmentTokens, &harness.ctx, json!({}))
        .await
        .unwrap();
    let list_json = serde_json::to_string(&listed).unwrap();
    for part in &secret_parts {
        assert!(!list_json.contains(part), "list leaked {part}");
    }
    assert_eq!(listed["tokens"][0]["token_id"], token.token_id);
    assert!(listed["tokens"][0].get("signature").is_none());
    assert!(listed["tokens"][0].get("nonce").is_none());

    let devices = execute_capability(CapabilityId::EnrollmentDevices, &harness.ctx, json!({}))
        .await
        .unwrap();
    assert_eq!(devices["devices"].as_array().unwrap().len(), 0);
    let status = execute_capability(CapabilityId::EnrollmentStatus, &harness.ctx, json!({}))
        .await
        .unwrap();
    assert_eq!(status["enabled"], true);
    assert_eq!(status["counts"]["tokens_active"], 1);
    assert_eq!(status["metrics"]["token_issued_total"], 1);
    let audit_json = serde_json::to_string(&*harness.audit.entries.lock().unwrap()).unwrap();
    let event_json = serde_json::to_string(&*harness.sink.events.lock().unwrap()).unwrap();
    for json in [
        list_json,
        audit_json,
        event_json,
        serde_json::to_string(&status).unwrap(),
    ] {
        for part in &secret_parts {
            assert!(!json.contains(part), "secret leaked into {json}");
        }
    }
    assert_eq!(harness.audit.entries.lock().unwrap().len(), 1);
    assert_eq!(harness.sink.events.lock().unwrap().len(), 1);

    // Revoke is idempotent and audit-logged once per transition.
    let revoked = execute_capability(
        CapabilityId::EnrollmentTokenRevoke,
        &harness.ctx,
        json!({"token_id": token.token_id, "reason": "test"}),
    )
    .await
    .unwrap();
    assert!(revoked["token"]["revoked_at"].is_string());
    let audits = harness.audit.entries.lock().unwrap().len();
    execute_capability(
        CapabilityId::EnrollmentTokenRevoke,
        &harness.ctx,
        json!({"token_id": token.token_id}),
    )
    .await
    .unwrap();
    assert_eq!(harness.audit.entries.lock().unwrap().len(), audits);
}

#[tokio::test]
async fn token_out_is_exclusive_private_and_refuses_symlinks_or_existing() {
    let harness = harness(None);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token.json");
    let issued = execute_capability(
        CapabilityId::EnrollmentTokenIssue,
        &harness.ctx,
        json!({"kind": "batch", "max_uses": 3, "token_out": path.clone()}),
    )
    .await
    .unwrap();
    assert!(issued["token"].is_null());
    assert!(issued.get("data").is_none());
    assert_eq!(issued["token_out"], path.to_string_lossy().as_ref());
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let token: EnrollmentTokenV1 = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    token
        .verify(&harness.coordinator.node_id(), nod_domain::time::now())
        .unwrap();

    // Existing file is refused before issuing a token.
    let count_before = harness.store.load().unwrap().tokens.len();
    let error = execute_capability(
        CapabilityId::EnrollmentTokenIssue,
        &harness.ctx,
        json!({"kind": "single-device", "token_out": path.clone()}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "invalid_input");
    assert_eq!(harness.store.load().unwrap().tokens.len(), count_before);

    // Symlink is refused and the target is untouched.
    let target = dir.path().join("target.json");
    std::fs::write(&target, b"keep").unwrap();
    let link = dir.path().join("link.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let error = execute_capability(
        CapabilityId::EnrollmentTokenIssue,
        &harness.ctx,
        json!({"kind": "single-device", "token_out": link.clone()}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "invalid_input");
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    assert_eq!(harness.store.load().unwrap().tokens.len(), count_before);
}

#[tokio::test]
async fn policy_deny_and_required_approval_are_enforced_and_audited() {
    let deny_policy = PolicySet::from_document(PolicyDocument {
        version: 1,
        default: PolicyEffect::Deny,
        approvers: Vec::new(),
        rules: vec![PolicyRule {
            id: "deny-issue".into(),
            actors: vec!["user:alice".into()],
            capabilities: vec!["enrollment_token_issue".into()],
            scope: None,
            effect: PolicyEffect::Deny,
            require_plan: false,
            max_hosts: None,
            windows: Vec::new(),
            canary_hold_secs: None,
            require_canary_healthy: false,

            surfaces: Vec::new(),
            option_paths: Vec::new(),
        }],
    });
    let deny_harness = harness(Some(deny_policy));
    let error = execute_capability(
        CapabilityId::EnrollmentTokenIssue,
        &deny_harness.ctx,
        json!({"kind": "single-device"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.denied");
    assert_eq!(deny_harness.audit.entries.lock().unwrap().len(), 0);
    assert_eq!(deny_harness.store.load().unwrap().tokens.len(), 0);

    let approval_policy = PolicySet::from_document(PolicyDocument {
        version: 1,
        default: PolicyEffect::Deny,
        approvers: vec!["user:approver".into()],
        rules: vec![PolicyRule {
            id: "approve-issue".into(),
            actors: vec!["user:alice".into()],
            capabilities: vec!["enrollment_token_issue".into()],
            scope: None,
            effect: PolicyEffect::RequireApproval,
            require_plan: false,
            max_hosts: None,
            windows: Vec::new(),
            canary_hold_secs: None,
            require_canary_healthy: false,

            surfaces: Vec::new(),
            option_paths: Vec::new(),
        }],
    });
    let approval_harness = harness(Some(approval_policy));
    let error = execute_capability(
        CapabilityId::EnrollmentTokenIssue,
        &approval_harness.ctx,
        json!({"kind": "single-device"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.body.code, "policy.approval_required");
    assert_eq!(approval_harness.store.load().unwrap().tokens.len(), 0);
}

#[test]
fn catalog_exposes_enrollment_operations_but_not_issue_over_mcp() {
    use nod_application::catalog::{catalog, spec};
    assert_eq!(catalog().len(), 72);
    assert!(!spec(CapabilityId::EnrollmentTokenIssue).mcp_exposed);
    let mcp_tools = catalog()
        .iter()
        .filter(|entry| entry.feature.is_none() && entry.mcp_exposed)
        .count();
    assert_eq!(mcp_tools, 67);
    let _ = (NodeId::parse_hex, EnrollmentError::Disabled);
}
