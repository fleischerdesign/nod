//! Application identity service: enrollment, rotation, revocation and signed
//! request verification over pure domain models and persistence ports.

use std::sync::Arc;

use nod_domain::errors::NodError;
use nod_domain::identity::{
    EnrolledNode, EnrollmentRequest, EnrollmentToken, IdentityError, IdentityState, NodeId,
    NodeKeypair, Nonce, RevocationList, RotationStatement, TrustAnchors,
};
use nod_domain::ports::identity::{IdentityStateStorePort, NodeKeyStorePort};
use nod_domain::time::Timestamp;
use nod_domain::trust::{RequestScope, SignedRequest, TrustError, VerifiedRequest};

/// Coordinates node identity material with identity/trust state storage.
pub struct IdentityService {
    key_store: Arc<dyn NodeKeyStorePort>,
    state_store: Arc<dyn IdentityStateStorePort>,
}

impl IdentityService {
    /// Builds the service over key and state store ports.
    pub fn new(
        key_store: Arc<dyn NodeKeyStorePort>,
        state_store: Arc<dyn IdentityStateStorePort>,
    ) -> Self {
        Self {
            key_store,
            state_store,
        }
    }

    /// Loads or generates the node key and verifies an optional pinned NodeId.
    pub fn ensure_identity(&self, pinned: Option<NodeId>) -> Result<NodeKeypair, NodError> {
        let keypair = self.key_store.load_or_generate()?;
        if let Some(pinned) = pinned {
            if keypair.node_id() != pinned {
                return Err(NodError::auth(
                    "node key does not match the pinned identity.node_id",
                ));
            }
        }
        Ok(keypair)
    }

    /// Initializes tenant/trust-domain and trust anchors on first use, and
    /// reconciles root-owned configuration anchors into persisted state until
    /// a signed trust update takes ownership.
    pub fn configure_state(
        &self,
        tenant: Option<String>,
        trust_domain: Option<String>,
        anchors: &TrustAnchors,
    ) -> Result<IdentityState, NodError> {
        let mut state = self.state_store.load()?;
        if state.trust.anchors.is_empty() {
            // A signed TrustUpdate always carries at least one anchor, so a
            // non-zero trust_version with no anchors is corrupt state; never
            // silently reset it via first-use initialization.
            if state.trust.trust_version > 0 {
                return Err(NodError::config(
                    "invalid identity trust state: trust_version > 0 with no persisted trust anchors",
                ));
            }
            state.trust = nod_domain::identity::TrustState::new(tenant, trust_domain, anchors);
            self.state_store.save(&state)?;
            return Ok(state);
        }
        // Validate persisted anchors before comparing/reconciling: corrupt
        // state must fail as a configuration error and never be silently
        // overwritten or wiped by configured anchors.
        let persisted = state.trust.trust_anchors().map_err(|error| {
            NodError::config(format!("invalid persisted identity trust anchors: {error}"))
        })?;
        // While trust_version is zero, root-owned node configuration owns the
        // persisted anchor set: reconcile added/removed configured anchors
        // without replacing tenant/trust-domain bindings, enrollment/nodes,
        // revocations or revocation/trust version counters. Once a signed
        // TrustUpdate has set trust_version, signed anchors take ownership and
        // configuration startup must not overwrite them. Empty configured
        // anchors are handled conservatively as a no-op so a partial config
        // cannot erase persisted trust state.
        if state.trust.trust_version == 0 && !anchors.is_empty() && &persisted != anchors {
            state.trust.anchors = anchors.to_hex_vec();
            self.state_store.save(&state)?;
        }
        Ok(state)
    }

    /// Enrolls a new node using a one-time coordinator-signed token.
    pub fn enroll_new(
        &self,
        token: &EnrollmentToken,
        hostname: &str,
        labels: std::collections::BTreeMap<String, String>,
        nonce: Nonce,
        now: Timestamp,
        expected_coordinator: &NodeId,
    ) -> Result<EnrolledNode, NodError> {
        let keypair = self.key_store.load_or_generate()?;
        let mut state = self.state_store.load()?;
        if let Some(tenant) = &state.trust.tenant {
            if tenant != &token.tenant {
                return Err(IdentityError::WrongTenant.into());
            }
        }
        if let Some(domain) = &state.trust.trust_domain {
            if domain != &token.trust_domain {
                return Err(IdentityError::WrongTrustDomain.into());
            }
        }
        let mut request = EnrollmentRequest {
            token_id: token.token_id.clone(),
            node_id: keypair.node_id(),
            hostname: hostname.to_string(),
            labels,
            tenant: token.tenant.clone(),
            trust_domain: token.trust_domain.clone(),
            nonce,
            issued_at: now,
            expires_at: token.expires_at,
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        request.sign(&keypair)?;
        let enrolled = state
            .enrollment
            .enroll_new(token, &request, now, expected_coordinator)?;
        state
            .trust
            .register_enrolled(hostname, enrolled.node_id, now)?;
        self.state_store.save(&state)?;
        Ok(enrolled)
    }

    /// Re-enrolls/reimages a hostname with a new key and revokes the old key.
    pub fn reenroll_replace(
        &self,
        token: &EnrollmentToken,
        hostname: &str,
        labels: std::collections::BTreeMap<String, String>,
        nonce: Nonce,
        now: Timestamp,
        expected_coordinator: &NodeId,
    ) -> Result<EnrolledNode, NodError> {
        let keypair = self.key_store.load_or_generate()?;
        let mut state = self.state_store.load()?;
        let old_node_id = state
            .enrollment
            .active_for_hostname(hostname)
            .map(|node| node.node_id)
            .ok_or(IdentityError::NotEnrolled)?;
        let mut request = EnrollmentRequest {
            token_id: token.token_id.clone(),
            node_id: keypair.node_id(),
            hostname: hostname.to_string(),
            labels,
            tenant: token.tenant.clone(),
            trust_domain: token.trust_domain.clone(),
            nonce,
            issued_at: now,
            expires_at: token.expires_at,
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        request.sign(&keypair)?;
        let enrolled =
            state
                .enrollment
                .reenroll_replace(token, &request, now, expected_coordinator)?;
        state
            .trust
            .replace_enrolled(hostname, old_node_id, enrolled.node_id, now)?;
        state
            .trust
            .local_revoke(old_node_id, now, "re-enrolled with a new key")?;
        self.state_store.save(&state)?;
        Ok(enrolled)
    }

    /// Locally decommissions a node and revokes its key.
    pub fn decommission(&self, node_id: NodeId, now: Timestamp) -> Result<EnrolledNode, NodError> {
        let mut state = self.state_store.load()?;
        let node = state.enrollment.decommission(&node_id, now)?;
        state
            .trust
            .local_revoke(node_id, now, "decommissioned by local admin")?;
        self.state_store.save(&state)?;
        Ok(node)
    }

    /// Applies a dual-signed rotation statement atomically.
    pub fn apply_rotation(
        &self,
        statement: &RotationStatement,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let mut state = self.state_store.load()?;
        state.trust.apply_rotation(statement, now)?;
        self.state_store.save(&state)?;
        Ok(())
    }

    /// Applies a signed revocation list, rejecting stale/expired/replayed lists.
    pub fn apply_revocation_list(
        &self,
        list: &RevocationList,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let mut state = self.state_store.load()?;
        state.trust.apply_revocation_list(list, now)?;
        self.state_store.save(&state)?;
        Ok(())
    }

    /// Locally revokes a key.
    pub fn local_revoke(
        &self,
        node_id: NodeId,
        now: Timestamp,
        reason: impl Into<String>,
    ) -> Result<(), NodError> {
        let mut state = self.state_store.load()?;
        state.trust.local_revoke(node_id, now, reason)?;
        self.state_store.save(&state)?;
        Ok(())
    }

    /// Verifies a signed request against the persisted trust anchors.
    pub fn verify_request(
        &self,
        request: &SignedRequest,
        expected: &RequestScope,
        now: Timestamp,
    ) -> Result<VerifiedRequest, NodError> {
        let state = self.state_store.load()?;
        let anchors = state.trust.trust_anchors()?;
        request.verify(&anchors, expected, now).map_err(|error| {
            NodError::from(match error {
                TrustError::Identity(_) => TrustError::InvalidInput(error.to_string()),
                other => other,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use nod_domain::identity::{EnrollmentStatus, RevocationEntry, RevocationList, Signature};
    use nod_domain::time::from_unix_secs;

    struct MemoryKeyStore {
        key: Mutex<Option<NodeKeypair>>,
    }

    impl MemoryKeyStore {
        fn new(key: NodeKeypair) -> Self {
            Self {
                key: Mutex::new(Some(key)),
            }
        }
    }

    impl NodeKeyStorePort for MemoryKeyStore {
        fn load_or_generate(&self) -> Result<NodeKeypair, NodError> {
            let mut slot = self.key.lock().unwrap();
            Ok(slot
                .get_or_insert_with(|| NodeKeypair::from_secret_bytes([99; 32]))
                .clone())
        }

        fn load(&self) -> Result<Option<NodeKeypair>, NodError> {
            Ok(self.key.lock().unwrap().clone())
        }

        fn store_atomic(&self, keypair: &NodeKeypair) -> Result<(), NodError> {
            *self.key.lock().unwrap() = Some(keypair.clone());
            Ok(())
        }
    }

    struct MemoryStateStore {
        state: Mutex<IdentityState>,
        saves: Mutex<usize>,
    }

    impl MemoryStateStore {
        fn new() -> Self {
            Self {
                state: Mutex::new(IdentityState::default()),
                saves: Mutex::new(0),
            }
        }
    }

    impl IdentityStateStorePort for MemoryStateStore {
        fn load(&self) -> Result<IdentityState, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }

        fn save(&self, state: &IdentityState) -> Result<(), NodError> {
            *self.state.lock().unwrap() = state.clone();
            *self.saves.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn now() -> Timestamp {
        from_unix_secs(1_700_000_000)
    }

    fn make_token(coordinator: &NodeKeypair, id: &str) -> EnrollmentToken {
        let mut token = EnrollmentToken {
            token_id: id.into(),
            tenant: "acme".into(),
            trust_domain: "default".into(),
            coordinator_node_id: coordinator.node_id(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([7; 32]),
            signature: Signature::from_bytes([0; 64]),
        };
        token.sign(coordinator).unwrap();
        token
    }

    #[test]
    fn service_enrolls_persists_and_reenrolls_with_revocation() {
        let coordinator = NodeKeypair::from_secret_bytes([10; 32]);
        let node = NodeKeypair::from_secret_bytes([20; 32]);
        let state_store = Arc::new(MemoryStateStore::new());
        let service = IdentityService::new(
            Arc::new(MemoryKeyStore::new(node.clone())),
            state_store.clone(),
        );
        let anchors = TrustAnchors::new([coordinator.node_id()]);
        service
            .configure_state(Some("acme".into()), Some("default".into()), &anchors)
            .unwrap();
        let token = make_token(&coordinator, "tok-1");
        let enrolled = service
            .enroll_new(
                &token,
                "web-1",
                BTreeMap::new(),
                Nonce::from_bytes([8; 32]),
                now(),
                &coordinator.node_id(),
            )
            .unwrap();
        assert_eq!(enrolled.node_id, node.node_id());
        assert_eq!(*state_store.saves.lock().unwrap(), 2);
        let state = state_store.load().unwrap();
        assert!(state.enrollment.is_active(&node.node_id()));
        assert!(state.trust.accepts("web-1", &node.node_id(), now()));

        // Re-enroll with a different key replaces and revokes the old key.
        let new_node = NodeKeypair::from_secret_bytes([21; 32]);
        let service_new = IdentityService::new(
            Arc::new(MemoryKeyStore::new(new_node.clone())),
            state_store.clone(),
        );
        let token_new = make_token(&coordinator, "tok-2");
        let replaced = service_new
            .reenroll_replace(
                &token_new,
                "web-1",
                BTreeMap::new(),
                Nonce::from_bytes([9; 32]),
                now(),
                &coordinator.node_id(),
            )
            .unwrap();
        assert_eq!(replaced.node_id, new_node.node_id());
        let state = state_store.load().unwrap();
        assert_eq!(
            state.enrollment.node(&node.node_id()).unwrap().status,
            EnrollmentStatus::Revoked
        );
        assert!(state.trust.is_revoked(&node.node_id(), now()));
        assert!(state.trust.accepts("web-1", &new_node.node_id(), now()));
        assert!(service_new
            .enroll_new(
                &token_new,
                "web-2",
                BTreeMap::new(),
                Nonce::from_bytes([9; 32]),
                now(),
                &coordinator.node_id(),
            )
            .unwrap_err()
            .to_string()
            .contains("already used"));
    }

    #[test]
    fn service_applies_rotation_and_revocation_and_verifies_requests() {
        let issuer = NodeKeypair::from_secret_bytes([30; 32]);
        let old = NodeKeypair::from_secret_bytes([31; 32]);
        let new = NodeKeypair::from_secret_bytes([32; 32]);
        let state_store = Arc::new(MemoryStateStore::new());
        let service = IdentityService::new(
            Arc::new(MemoryKeyStore::new(old.clone())),
            state_store.clone(),
        );
        let anchors = TrustAnchors::new([issuer.node_id()]);
        service
            .configure_state(Some("acme".into()), Some("default".into()), &anchors)
            .unwrap();
        let token = make_token(&issuer, "tok-rot");
        service
            .enroll_new(
                &token,
                "web-1",
                BTreeMap::new(),
                Nonce::from_bytes([12; 32]),
                now(),
                &issuer.node_id(),
            )
            .unwrap();

        let mut statement = RotationStatement {
            hostname: "web-1".into(),
            old_node_id: old.node_id(),
            new_node_id: new.node_id(),
            sequence: 2,
            tenant: "acme".into(),
            trust_domain: "default".into(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            overlap_until: from_unix_secs(1_700_000_300),
            nonce: Nonce::from_bytes([13; 32]),
            old_signature: Signature::from_bytes([0; 64]),
            new_signature: Signature::from_bytes([0; 64]),
        };
        statement.sign(&old, &new).unwrap();
        service.apply_rotation(&statement, now()).unwrap();
        assert!(state_store
            .load()
            .unwrap()
            .trust
            .accepts("web-1", &new.node_id(), now()));
        assert!(service
            .apply_rotation(&statement, now())
            .unwrap_err()
            .to_string()
            .contains("stale"));

        let mut list = RevocationList {
            version: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issuer: issuer.node_id(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            entries: vec![RevocationEntry {
                node_id: new.node_id(),
                revoked_at: now(),
                grace_until: None,
                reason: "test".into(),
            }],
            signature: Signature::from_bytes([0; 64]),
        };
        list.sign(&issuer).unwrap();
        service.apply_revocation_list(&list, now()).unwrap();
        assert!(state_store
            .load()
            .unwrap()
            .trust
            .is_revoked(&new.node_id(), now()));

        // Signed request verification uses persisted anchors.
        let mut request = SignedRequest {
            request_id: "req-1".into(),
            operation: "deploy_apply".into(),
            capability: nod_domain::capability::NodeCapabilityId::parse("exec.activate").unwrap(),
            target: "web-1".into(),
            plan_hash: Some("plan-1".into()),
            authority_epoch: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            actor_chain: vec![nod_domain::trust::Principal::platform(
                "acme",
                "alice",
                vec!["operator".into()],
            )],
            delegation_grant: None,
            approval_assertion: None,
            issued_at: now(),
            deadline: from_unix_secs(1_700_000_300),
            nonce: Nonce::from_bytes([14; 32]),
            signer: issuer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(&issuer).unwrap();
        let scope = RequestScope {
            capability: Some(request.capability.clone()),
            target: Some("web-1".into()),
            operation: Some("deploy_apply".into()),
            plan_hash: Some("plan-1".into()),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            authority_epoch: None,
        };
        assert!(service.verify_request(&request, &scope, now()).is_ok());
        assert!(service
            .verify_request(&request, &scope, from_unix_secs(1_700_000_301))
            .is_err());
    }

    #[test]
    fn configure_state_initializes_first_use_state_once() {
        let anchor = NodeKeypair::from_secret_bytes([40; 32]);
        let store = Arc::new(MemoryStateStore::new());
        let service = IdentityService::new(
            Arc::new(MemoryKeyStore::new(NodeKeypair::from_secret_bytes(
                [41; 32],
            ))),
            store.clone(),
        );
        let anchors = TrustAnchors::new([anchor.node_id()]);

        let state = service
            .configure_state(Some("acme".into()), Some("default".into()), &anchors)
            .unwrap();
        assert_eq!(state.trust.tenant.as_deref(), Some("acme"));
        assert_eq!(state.trust.trust_domain.as_deref(), Some("default"));
        assert_eq!(state.trust.anchors, anchors.to_hex_vec());
        assert_eq!(state.trust.trust_version, 0);
        assert_eq!(state.trust.revocation_list_version, 0);
        assert_eq!(*store.saves.lock().unwrap(), 1);

        service
            .configure_state(Some("acme".into()), Some("default".into()), &anchors)
            .unwrap();
        assert_eq!(*store.saves.lock().unwrap(), 1);
    }

    #[test]
    fn configure_state_reconciles_added_and_removed_anchors_before_signed_update() {
        let first = NodeKeypair::from_secret_bytes([42; 32]);
        let second = NodeKeypair::from_secret_bytes([43; 32]);
        let store = Arc::new(MemoryStateStore::new());
        let service = IdentityService::new(
            Arc::new(MemoryKeyStore::new(NodeKeypair::from_secret_bytes(
                [44; 32],
            ))),
            store.clone(),
        );

        let first_only = TrustAnchors::new([first.node_id()]);
        service
            .configure_state(Some("acme".into()), Some("default".into()), &first_only)
            .unwrap();
        assert_eq!(*store.saves.lock().unwrap(), 1);

        let both = TrustAnchors::new([first.node_id(), second.node_id()]);
        let state = service
            .configure_state(Some("acme".into()), Some("default".into()), &both)
            .unwrap();
        assert_eq!(state.trust.anchors, both.to_hex_vec());
        assert_eq!(*store.saves.lock().unwrap(), 2);

        let second_only = TrustAnchors::new([second.node_id()]);
        let state = service
            .configure_state(Some("acme".into()), Some("default".into()), &second_only)
            .unwrap();
        assert_eq!(state.trust.anchors, second_only.to_hex_vec());
        assert_eq!(*store.saves.lock().unwrap(), 3);

        service
            .configure_state(Some("acme".into()), Some("default".into()), &second_only)
            .unwrap();
        assert_eq!(*store.saves.lock().unwrap(), 3);
    }

    #[test]
    fn configure_state_reconcile_preserves_enrollment_revocations_and_versions() {
        let coordinator = NodeKeypair::from_secret_bytes([45; 32]);
        let node = NodeKeypair::from_secret_bytes([46; 32]);
        let revoked = NodeKeypair::from_secret_bytes([47; 32]);
        let added = NodeKeypair::from_secret_bytes([48; 32]);
        let store = Arc::new(MemoryStateStore::new());
        let service =
            IdentityService::new(Arc::new(MemoryKeyStore::new(node.clone())), store.clone());
        let initial = TrustAnchors::new([coordinator.node_id()]);
        service
            .configure_state(Some("acme".into()), Some("default".into()), &initial)
            .unwrap();
        let token = make_token(&coordinator, "tok-preserve");
        service
            .enroll_new(
                &token,
                "web-1",
                BTreeMap::new(),
                Nonce::from_bytes([15; 32]),
                now(),
                &coordinator.node_id(),
            )
            .unwrap();
        let mut list = RevocationList {
            version: 3,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issuer: coordinator.node_id(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            entries: vec![RevocationEntry {
                node_id: revoked.node_id(),
                revoked_at: now(),
                grace_until: None,
                reason: "preserve".into(),
            }],
            signature: Signature::from_bytes([0; 64]),
        };
        list.sign(&coordinator).unwrap();
        service.apply_revocation_list(&list, now()).unwrap();
        let before = store.load().unwrap();
        let saves_before = *store.saves.lock().unwrap();

        let updated = TrustAnchors::new([coordinator.node_id(), added.node_id()]);
        let state = service
            .configure_state(Some("other".into()), Some("other-domain".into()), &updated)
            .unwrap();
        assert_eq!(state.trust.anchors, updated.to_hex_vec());
        assert_eq!(state.trust.tenant.as_deref(), Some("acme"));
        assert_eq!(state.trust.trust_domain.as_deref(), Some("default"));
        assert_eq!(state.trust.nodes, before.trust.nodes);
        assert_eq!(state.trust.revocations, before.trust.revocations);
        assert_eq!(
            state.trust.nodes.get("web-1").unwrap().active,
            node.node_id()
        );
        assert!(state.enrollment.is_active(&node.node_id()));
        assert!(state.trust.is_revoked(&revoked.node_id(), now()));
        assert_eq!(state.trust.revocation_list_version, 3);
        assert_eq!(state.trust.trust_version, before.trust.trust_version);
        assert_eq!(*store.saves.lock().unwrap(), saves_before + 1);
    }

    #[test]
    fn configure_state_does_not_override_signed_trust_update_anchors() {
        let original = NodeKeypair::from_secret_bytes([49; 32]);
        let signed_first = NodeKeypair::from_secret_bytes([50; 32]);
        let signed_second = NodeKeypair::from_secret_bytes([51; 32]);
        let store = Arc::new(MemoryStateStore::new());
        let service = IdentityService::new(
            Arc::new(MemoryKeyStore::new(NodeKeypair::from_secret_bytes(
                [52; 32],
            ))),
            store.clone(),
        );
        let initial = TrustAnchors::new([original.node_id()]);
        service
            .configure_state(Some("acme".into()), Some("default".into()), &initial)
            .unwrap();
        let mut state = store.load().unwrap();
        let signed = TrustAnchors::new([signed_first.node_id(), signed_second.node_id()]);
        state
            .trust
            .apply_trust_update(4, &signed, Some(0), now())
            .unwrap();
        store.save(&state).unwrap();
        let saves_before = *store.saves.lock().unwrap();

        let configured = TrustAnchors::new([original.node_id(), signed_first.node_id()]);
        let state = service
            .configure_state(Some("acme".into()), Some("default".into()), &configured)
            .unwrap();
        assert_eq!(state.trust.anchors, signed.to_hex_vec());
        assert_eq!(state.trust.trust_version, 4);
        assert_eq!(*store.saves.lock().unwrap(), saves_before);
    }

    #[test]
    fn configure_state_rejects_invalid_persisted_anchors() {
        let anchor = NodeKeypair::from_secret_bytes([53; 32]);
        let store = Arc::new(MemoryStateStore::new());
        let mut state = IdentityState::default();
        state.trust.anchors = vec!["not-a-node-id".into()];
        store.save(&state).unwrap();
        let service = IdentityService::new(
            Arc::new(MemoryKeyStore::new(NodeKeypair::from_secret_bytes(
                [54; 32],
            ))),
            store.clone(),
        );

        let error = service
            .configure_state(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([anchor.node_id()]),
            )
            .unwrap_err();
        assert!(matches!(error, NodError::Config { .. }), "{error:?}");
        assert!(
            error
                .to_string()
                .contains("invalid persisted identity trust anchors"),
            "{error}"
        );
        assert_eq!(
            store.load().unwrap().trust.anchors,
            vec!["not-a-node-id".to_string()]
        );
        assert_eq!(*store.saves.lock().unwrap(), 1);
    }

    #[test]
    fn configure_state_rejects_signed_version_without_persisted_anchors() {
        let anchor = NodeKeypair::from_secret_bytes([55; 32]);
        let store = Arc::new(MemoryStateStore::new());
        let mut state = IdentityState::default();
        state.trust.trust_version = 2;
        store.save(&state).unwrap();
        let service = IdentityService::new(
            Arc::new(MemoryKeyStore::new(NodeKeypair::from_secret_bytes(
                [56; 32],
            ))),
            store.clone(),
        );

        let error = service
            .configure_state(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([anchor.node_id()]),
            )
            .unwrap_err();
        assert!(matches!(error, NodError::Config { .. }), "{error:?}");
        assert_eq!(*store.saves.lock().unwrap(), 1);
    }

    #[test]
    fn configure_state_empty_configured_anchors_preserves_persisted_state() {
        let anchor = NodeKeypair::from_secret_bytes([57; 32]);
        let store = Arc::new(MemoryStateStore::new());
        let service = IdentityService::new(
            Arc::new(MemoryKeyStore::new(NodeKeypair::from_secret_bytes(
                [58; 32],
            ))),
            store.clone(),
        );
        let anchors = TrustAnchors::new([anchor.node_id()]);
        service
            .configure_state(Some("acme".into()), Some("default".into()), &anchors)
            .unwrap();
        let saves_before = *store.saves.lock().unwrap();

        let state = service
            .configure_state(None, None, &TrustAnchors::default())
            .unwrap();
        assert_eq!(state.trust.anchors, anchors.to_hex_vec());
        assert_eq!(state.trust.tenant.as_deref(), Some("acme"));
        assert_eq!(state.trust.trust_domain.as_deref(), Some("default"));
        assert_eq!(*store.saves.lock().unwrap(), saves_before);
    }
}
