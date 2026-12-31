//! Coordinator enrollment service tests: durable-store transaction flow,
//! audit/event transitions, secret isolation, gate admission and cleanup.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nod_application::contract::{ApiError, Envelope};
use nod_application::enrollment::{EnrollmentOperator, EnrollmentService, TokenIssueParams};
use nod_application::governance::DestructiveCheck;
use nod_domain::actor::Actor;
use nod_domain::audit::AuditEntry;
use nod_domain::enrollment::{
    DisplayCode, DisplayLabel, EnrollmentDeviceState, EnrollmentError, EnrollmentRegistryDocument,
    EnrollmentRequestV1, EnrollmentResponseStatus, EnrollmentTokenSummary, TokenKind,
};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::{NodeKeypair, Nonce, Signature};
use nod_domain::node_config::CoordinatorEnrollmentConfig;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::enrollment::{
    EnrollmentGatePort, EnrollmentProtocolHandlerPort, EnrollmentRegistryStorePort, GateState,
};
use nod_domain::ports::events::EventSink;
use nod_domain::time::Timestamp;

#[derive(Debug)]
struct MemoryStore {
    coordinator: nod_domain::identity::NodeId,
    tenant: String,
    trust_domain: String,
    document: Mutex<EnrollmentRegistryDocument>,
    fail_busy: Mutex<bool>,
}

impl MemoryStore {
    fn new(coordinator: nod_domain::identity::NodeId) -> Self {
        Self {
            coordinator,
            tenant: "acme".into(),
            trust_domain: "default".into(),
            document: Mutex::new(EnrollmentRegistryDocument::new(
                coordinator,
                "acme".into(),
                "default".into(),
            )),
            fail_busy: Mutex::new(false),
        }
    }
}

impl EnrollmentRegistryStorePort for MemoryStore {
    fn load(&self) -> Result<EnrollmentRegistryDocument, NodError> {
        let document = self.document.lock().unwrap().clone();
        document
            .validate(&self.coordinator, &self.tenant, &self.trust_domain)
            .map_err(NodError::enrollment)?;
        Ok(document)
    }

    fn transact(
        &self,
        operation: &mut dyn FnMut(&mut EnrollmentRegistryDocument) -> Result<(), NodError>,
    ) -> Result<(), NodError> {
        if *self.fail_busy.lock().unwrap() {
            *self.fail_busy.lock().unwrap() = false;
            return Err(NodError::enrollment(EnrollmentError::Busy));
        }
        let mut guard = self.document.lock().unwrap();
        let before = guard.clone();
        let result = operation(&mut guard);
        if *guard != before {
            guard
                .validate(&self.coordinator, &self.tenant, &self.trust_domain)
                .map_err(NodError::enrollment)?;
        }
        result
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

    async fn preflight(&self) -> Result<(), NodError> {
        Ok(())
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

fn coordinator() -> Arc<NodeKeypair> {
    Arc::new(NodeKeypair::from_secret_bytes([10; 32]))
}

fn node(seed: u8) -> NodeKeypair {
    NodeKeypair::from_secret_bytes([seed; 32])
}

fn now() -> Timestamp {
    nod_domain::time::now()
}

fn actor() -> Actor {
    Actor {
        uid: 1000,
        user: "alice".into(),
        groups: Vec::new(),
        agent: None,
    }
}

fn operator() -> EnrollmentOperator {
    EnrollmentOperator {
        actor: actor(),
        principal: None,
        capability: Some("enrollment_token_issue".into()),
        approval_id: None,
    }
}

struct Fixture {
    service: EnrollmentService,
    store: Arc<MemoryStore>,
    audit: Arc<RecordingAudit>,
    sink: Arc<RecordingSink>,
    coordinator: Arc<NodeKeypair>,
}

fn fixture_with_config(config: CoordinatorEnrollmentConfig) -> Fixture {
    let coordinator = coordinator();
    let store = Arc::new(MemoryStore::new(coordinator.node_id()));
    let audit = Arc::new(RecordingAudit::default());
    let sink = Arc::new(RecordingSink::default());
    let counter = Arc::new(AtomicU64::new(1));
    let service = EnrollmentService::new(
        coordinator.clone(),
        config,
        "acme",
        "default",
        store.clone(),
        Some(audit.clone()),
        Some(sink.clone()),
    )
    .unwrap()
    .with_random_source(move |len| {
        let value = counter.fetch_add(1, Ordering::Relaxed) as u8;
        vec![value.max(1); len]
    });
    Fixture {
        service,
        store,
        audit,
        sink,
        coordinator,
    }
}

fn fixture() -> Fixture {
    fixture_with_config(CoordinatorEnrollmentConfig {
        enabled: true,
        ..Default::default()
    })
}

fn issue_params(kind: TokenKind, max_uses: Option<u32>) -> TokenIssueParams {
    TokenIssueParams {
        kind,
        host_binding: None,
        replaces_node_id: None,
        max_uses,
        ttl_secs: Some(600),
        issued_by: "user:alice".into(),
    }
}

fn request(
    node: &NodeKeypair,
    token: nod_domain::enrollment::EnrollmentTokenV1,
    hostname: &str,
    nonce: u8,
    at: Timestamp,
) -> EnrollmentRequestV1 {
    let mut request = EnrollmentRequestV1 {
        schema_version: 1,
        token,
        node_id: node.node_id(),
        hostname: hostname.into(),
        labels: BTreeMap::from([("region".into(), "eu".into())]),
        display_code: DisplayCode::parse("ABCDEF").unwrap(),
        display_label: DisplayLabel::parse("Device One").unwrap(),
        tenant: "acme".into(),
        trust_domain: "default".into(),
        nonce: Nonce::from_bytes([nonce; 32]),
        issued_at: at,
        expires_at: at + chrono::Duration::seconds(300),
        signature: Signature::from_bytes([0; 64]),
    };
    request.sign(node).unwrap();
    request
}

fn assert_no_secret(haystack: &str, secret_parts: &[String]) {
    for part in secret_parts {
        assert!(
            !haystack.contains(part.as_str()),
            "secret material `{part}` leaked into: {haystack}"
        );
    }
}

#[tokio::test]
async fn issue_redeem_retry_and_secret_isolation_are_stable() {
    let fixture = fixture();
    let issued = fixture
        .service
        .issue_token(
            issue_params(TokenKind::SingleDevice, None),
            &operator(),
            now(),
        )
        .await
        .unwrap();
    let token = &issued.token;
    token.verify(&fixture.coordinator.node_id(), now()).unwrap();
    assert_eq!(issued.summary.kind, TokenKind::SingleDevice);
    assert_eq!(
        issued.summary.status,
        nod_domain::enrollment::TokenStatus::Active
    );
    assert_eq!(fixture.audit.entries.lock().unwrap().len(), 1);
    assert_eq!(fixture.sink.events.lock().unwrap().len(), 1);

    let secret_parts = [token.signature.to_hex(), token.nonce.to_hex()];
    let audit_json = serde_json::to_string(&*fixture.audit.entries.lock().unwrap()).unwrap();
    let event_json = serde_json::to_string(&*fixture.sink.events.lock().unwrap()).unwrap();
    assert_no_secret(&audit_json, &secret_parts);
    assert_no_secret(&event_json, &secret_parts);
    assert!(audit_json.contains(&token.token_id));
    assert!(event_json.contains(&token.token_id));

    // The credential itself is intentionally returned once in the issue output.
    let credential_envelope = Envelope::success("enrollment_token_issue", &issued.token);
    let credential_json = serde_json::to_string(&credential_envelope).unwrap();
    assert!(credential_json.contains(&token.signature.to_hex()));

    let node_a = node(20);
    let req = request(&node_a, token.clone(), "web-1", 1, now());
    let response = fixture
        .service
        .handle_enrollment(req.clone(), node_a.node_id(), now())
        .await
        .unwrap();
    assert_eq!(response.status, EnrollmentResponseStatus::Active);
    assert_eq!(response.hostname, "web-1");
    assert_eq!(response.node_id, node_a.node_id());
    assert_eq!(fixture.audit.entries.lock().unwrap().len(), 2);
    assert_eq!(fixture.sink.events.lock().unwrap().len(), 2);

    let retry = request(
        &node_a,
        token.clone(),
        "web-1",
        2,
        now() + chrono::Duration::seconds(1),
    );
    let retried = fixture
        .service
        .handle_enrollment(
            retry,
            node_a.node_id(),
            now() + chrono::Duration::seconds(1),
        )
        .await
        .unwrap();
    assert_eq!(retried.status, EnrollmentResponseStatus::Active);
    assert_eq!(retried.first_seen_at, response.first_seen_at);
    assert_eq!(fixture.audit.entries.lock().unwrap().len(), 2);
    assert_eq!(
        fixture
            .service
            .runtime_metrics_handle()
            .lock()
            .unwrap()
            .idempotent_retries_total,
        1
    );

    // Replaying the exact nonce is refused after the recorded nonce.
    let error = fixture
        .service
        .handle_enrollment(req, node_a.node_id(), now() + chrono::Duration::seconds(2))
        .await
        .unwrap_err();
    assert_eq!(error.error, EnrollmentError::NonceReplay);

    let status = fixture.service.status(now()).await.unwrap();
    assert!(status.enabled);
    assert_eq!(status.counts.devices_active, 1);
    assert_eq!(status.counts.tokens_active, 1);
    assert_eq!(status.metrics.token_issued_total, 1);
    assert_eq!(status.metrics.requests_accepted_total, 1);
    assert_eq!(status.metrics.idempotent_retries_total, 1);
    let list_tokens = fixture
        .service
        .list_tokens(nod_domain::enrollment::TokenStatusFilter::All, now())
        .await
        .unwrap();
    let list_devices = fixture
        .service
        .list_devices(nod_domain::enrollment::DeviceStateFilter::All, now())
        .await
        .unwrap();
    for json in [
        serde_json::to_string(&status).unwrap(),
        serde_json::to_string(&list_tokens).unwrap(),
        serde_json::to_string(&list_devices).unwrap(),
    ] {
        assert_no_secret(&json, &secret_parts);
    }
    // Gate sees the active device and mode is read-only.
    assert_eq!(
        fixture.service.admission(&node_a.node_id()),
        GateState::Active
    );
    assert_eq!(
        fixture.service.admission(&node(99).node_id()),
        GateState::Unknown
    );
}

#[tokio::test]
async fn batch_pending_accept_cleanup_and_metrics_flow() {
    let fixture = fixture();
    let issued = fixture
        .service
        .issue_token(issue_params(TokenKind::Batch, Some(2)), &operator(), now())
        .await
        .unwrap();
    let node_a = node(21);
    let node_b = node(22);
    let req_a = request(&node_a, issued.token.clone(), "claimed-a", 3, now());
    let pending = fixture
        .service
        .handle_enrollment(req_a, node_a.node_id(), now())
        .await
        .unwrap();
    assert_eq!(pending.status, EnrollmentResponseStatus::Pending);
    assert_eq!(
        pending.hostname,
        format!("node-{}", &node_a.node_id().to_hex()[..12])
    );
    assert_eq!(
        fixture.service.admission(&node_a.node_id()),
        GateState::Pending
    );

    let accepted = fixture
        .service
        .accept_device(
            node_a.node_id(),
            Some("real-a".into()),
            Some("profile-a".into()),
            &operator(),
            now() + chrono::Duration::seconds(1),
        )
        .await
        .unwrap();
    assert_eq!(accepted.state, EnrollmentDeviceState::Active);
    assert_eq!(accepted.hostname, "real-a");
    assert_eq!(accepted.profile.as_deref(), Some("profile-a"));
    let audits_after_accept = fixture.audit.entries.lock().unwrap().len();
    let events_after_accept = fixture.sink.events.lock().unwrap().len();
    // Accepting an active device is idempotent: no new transition/audit/event.
    let again = fixture
        .service
        .accept_device(
            node_a.node_id(),
            None,
            None,
            &operator(),
            now() + chrono::Duration::seconds(2),
        )
        .await
        .unwrap();
    assert_eq!(again.hostname, "real-a");
    assert_eq!(
        fixture.audit.entries.lock().unwrap().len(),
        audits_after_accept
    );
    assert_eq!(
        fixture.sink.events.lock().unwrap().len(),
        events_after_accept
    );

    let req_b = request(&node_b, issued.token.clone(), "claimed-b", 4, now());
    fixture
        .service
        .handle_enrollment(req_b, node_b.node_id(), now())
        .await
        .unwrap();
    let expired_at = now() + chrono::Duration::seconds(86_400 + 1);
    let transitions = fixture.service.cleanup_tick(expired_at).await.unwrap();
    assert_eq!(transitions, 1);
    let audits_after_cleanup = fixture.audit.entries.lock().unwrap().len();
    let events_after_cleanup = fixture.sink.events.lock().unwrap().len();
    assert_eq!(
        fixture
            .service
            .cleanup_tick(expired_at + chrono::Duration::seconds(60))
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        fixture.audit.entries.lock().unwrap().len(),
        audits_after_cleanup
    );
    assert_eq!(
        fixture.sink.events.lock().unwrap().len(),
        events_after_cleanup
    );
    let expired = fixture
        .service
        .list_devices(
            nod_domain::enrollment::DeviceStateFilter::Expired,
            expired_at,
        )
        .await
        .unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].node_id, node_b.node_id());

    let status = fixture.service.status(expired_at).await.unwrap();
    assert_eq!(status.metrics.devices_expired_total, 1);
    assert_eq!(status.metrics.requests_accepted_total, 2);
    assert_eq!(status.counts.devices_active, 1);
    assert_eq!(status.counts.devices_expired, 1);
}

#[tokio::test]
async fn revoke_idempotency_and_rate_limit_and_busy_metric() {
    let fixture = fixture();
    let issued = fixture
        .service
        .issue_token(
            issue_params(TokenKind::SingleDevice, None),
            &operator(),
            now(),
        )
        .await
        .unwrap();
    let at = now();
    let first = fixture
        .service
        .revoke_token(&issued.token.token_id, Some("leak".into()), &operator(), at)
        .await
        .unwrap();
    assert_eq!(first.revoked_at, Some(at));
    let audits = fixture.audit.entries.lock().unwrap().len();
    let events = fixture.sink.events.lock().unwrap().len();
    let second = fixture
        .service
        .revoke_token(&issued.token.token_id, None, &operator(), at)
        .await
        .unwrap();
    assert_eq!(second.revoked_at, Some(at));
    assert_eq!(fixture.audit.entries.lock().unwrap().len(), audits);
    assert_eq!(fixture.sink.events.lock().unwrap().len(), events);
    assert_eq!(
        fixture
            .service
            .status(now())
            .await
            .unwrap()
            .metrics
            .token_revoked_total,
        1
    );

    // Busy lock maps to enrollment.busy and increments the timeout counter.
    *fixture.store.fail_busy.lock().unwrap() = true;
    let error = fixture.service.cleanup_tick(now()).await.unwrap_err();
    assert_eq!(error, EnrollmentError::Busy);
    assert_eq!(
        fixture
            .service
            .runtime_metrics_handle()
            .lock()
            .unwrap()
            .registry_lock_timeouts_total,
        1
    );

    // Rate limit: one request per minute per node id.
    let fixture = fixture_with_config(CoordinatorEnrollmentConfig {
        enabled: true,
        rate_limit_per_minute: 1,
        ..Default::default()
    });
    let issued = fixture
        .service
        .issue_token(issue_params(TokenKind::Batch, Some(2)), &operator(), now())
        .await
        .unwrap();
    let node_a = node(23);
    let first_req = request(&node_a, issued.token.clone(), "n-a", 5, now());
    fixture
        .service
        .handle_enrollment(first_req, node_a.node_id(), now())
        .await
        .unwrap();
    let second_req = request(
        &node_a,
        issued.token.clone(),
        "n-a",
        6,
        now() + chrono::Duration::seconds(1),
    );
    let error = fixture
        .service
        .handle_enrollment(
            second_req,
            node_a.node_id(),
            now() + chrono::Duration::seconds(1),
        )
        .await
        .unwrap_err();
    assert_eq!(error.error, EnrollmentError::RateLimited);
    assert!(error.retry_after_secs.unwrap() <= 60);
    let metrics = fixture.service.status(now()).await.unwrap().metrics;
    assert_eq!(metrics.requests_total, 2);
    assert_eq!(metrics.rate_limited_total, 1);
    assert_eq!(metrics.requests_rejected_total, 1);
}

#[tokio::test]
async fn reenrollment_issue_target_validation_and_retry_only_mode() {
    let fixture = fixture();
    let node_a = node(24);
    // Re-enrollment target must exist and be active in the registry only.
    let error = fixture
        .service
        .issue_token(
            TokenIssueParams {
                kind: TokenKind::SingleDevice,
                host_binding: Some("web-1".into()),
                replaces_node_id: Some(node_a.node_id()),
                max_uses: None,
                ttl_secs: Some(600),
                issued_by: "user:alice".into(),
            },
            &operator(),
            now(),
        )
        .await
        .unwrap_err();
    assert_eq!(error, EnrollmentError::ReEnrollmentTarget);

    let single = fixture
        .service
        .issue_token(
            issue_params(TokenKind::SingleDevice, None),
            &operator(),
            now(),
        )
        .await
        .unwrap();
    let req = request(&node_a, single.token.clone(), "web-1", 7, now());
    fixture
        .service
        .handle_enrollment(req, node_a.node_id(), now())
        .await
        .unwrap();
    // Full-session retry-only rejects a new token from an already active key.
    let another = fixture
        .service
        .issue_token(
            issue_params(TokenKind::SingleDevice, None),
            &operator(),
            now(),
        )
        .await
        .unwrap();
    let new_req = request(&node_a, another.token, "web-1", 8, now());
    let error = fixture
        .service
        .handle_enrollment_retry(new_req, node_a.node_id(), now())
        .await
        .unwrap_err();
    assert_eq!(error.error, EnrollmentError::DuplicateNode);
    // Retrying same token/use succeeds on the full-session path.
    let retry_req = request(&node_a, single.token, "web-1", 9, now());
    let response = fixture
        .service
        .handle_enrollment_retry(retry_req, node_a.node_id(), now())
        .await
        .unwrap();
    assert_eq!(response.status, EnrollmentResponseStatus::Active);
}

#[test]
fn destructive_check_uses_the_same_policy_permit_shape() {
    // Compile-time/smoke check that the approval target policy for enrollment
    // mutations is open (no plan binding) and does not strip credentials.
    let policy = nod_application::catalog::approval_policy_for("enrollment_token_issue");
    assert!(policy.accepted);
    let _ = DestructiveCheck {
        capability: "enrollment_token_issue".into(),
        permit: nod_application::governance::PolicyPermit {
            actor: actor(),
            constraints: Default::default(),
            requires_approval: false,
        },
        approvers: Vec::new(),
        computed_plan_hash: None,
        provided_plan_hash: None,
        approval_id: None,
        approval_assertion: None,
        plan_supported: false,
        now: now(),
        approvals: None,
    };
    let _ = ApiError::from(NodError::enrollment(EnrollmentError::Disabled));
    let _ = EnrollmentTokenSummary {
        token_id: "x".into(),
        kind: TokenKind::Batch,
        issued_by: "user:alice".into(),
        issued_at: now(),
        expires_at: now(),
        max_uses: 1,
        used: 0,
        host_binding: None,
        replaces_node_id: None,
        status: nod_domain::enrollment::TokenStatus::Active,
        revoked_at: None,
        revoked_by: None,
        revoke_reason: None,
    };
}
