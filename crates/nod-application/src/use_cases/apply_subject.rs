//! Apply-side Policy v2 subject derivation from the plan-bound config gate
//! record (CFG-5b-1 F1).

use std::collections::BTreeSet;

use crate::contract::ApiError;
use crate::operations::OperationsContext;
use crate::use_cases::config_support::{policy_subject_with_inventory, subject_unavailable};
use nod_domain::config_gate::GateRecord;
use nod_domain::config_intent::{intent_set_delta, intent_set_digest, IntentSet};
use nod_domain::config_layer::OptionPath;
use nod_domain::errors::NodError;
use nod_domain::gitops::GitOpsPlanConfigGate;
use nod_domain::governance::ConfigPolicySubject;
use nod_domain::host::HostEntity;

/// How the apply subject paths were derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplySubjectBasis {
    /// Changed intent paths from a verified base/revision delta.
    Delta,
    /// All revision intent paths because the gate record or verified base was
    /// unavailable.
    RevisionFull,
}

impl ApplySubjectBasis {
    /// Stable audit detail label.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ApplySubjectBasis::Delta => "delta",
            ApplySubjectBasis::RevisionFull => "revision_full",
        }
    }
}

/// Derived apply-side config subject plus gate evidence for audits.
#[derive(Debug, Clone)]
pub(crate) struct ApplySubject {
    /// Bounded Policy v2 subject (surface, systems, paths).
    pub subject: ConfigPolicySubject,
    /// Gate digest from the plan binding.
    pub gate_digest: String,
    /// Base revision from the plan binding.
    pub base_revision: String,
    /// Revision commit from the plan binding.
    pub revision: String,
    /// Intent-set digest of the revision (verified against the gate record).
    pub intent_set_digest: String,
    /// Changed intent ids recorded by the gate (empty when no record exists).
    pub changed_ids: Vec<String>,
    /// Whether paths came from the delta or the full revision intent set.
    pub basis: ApplySubjectBasis,
}

fn evidence_mismatch(detail: impl std::fmt::Display) -> ApiError {
    ApiError::from(NodError::config_layer(
        "config.evidence_mismatch",
        detail.to_string(),
    ))
}

fn all_revision_paths(set: &IntentSet) -> BTreeSet<OptionPath> {
    set.iter()
        .filter_map(|(_, document)| document.path.clone())
        .collect()
}

fn delta_ids(delta: &nod_domain::config_intent::IntentSetDelta) -> Vec<String> {
    delta.ids.iter().map(|id| id.as_str().to_string()).collect()
}

/// Derives the `deploy_apply` Policy v2 subject from the plan's
/// `config_gate` binding.
///
/// The gate record is loaded by digest and verified; revision intent contents
/// are checked against the record digest and changed ids. A missing record or
/// an unverified/unavailable base falls back conservatively to all revision
/// intent paths (`subject_basis = revision_full`).
pub(crate) async fn derive_apply_subject(
    ctx: &OperationsContext,
    gate: &GitOpsPlanConfigGate,
    plan_hosts: &[String],
    inventory: &[HostEntity],
) -> Result<ApplySubject, ApiError> {
    let service = ctx.config_layer().map_err(|error| {
        subject_unavailable(format!(
            "configuration layer unavailable: {}",
            error.body.message
        ))
    })?;
    let surface_id = service
        .select_surface(None)
        .map_err(|error| subject_unavailable(format!("surface unavailable: {error}")))?
        .surface_id()
        .to_string();
    let record = match service.evidence_store() {
        Some(store) => store
            .get_gate(ctx.flake_path(), &gate.gate_digest)
            .await
            .map_err(|error| subject_unavailable(format!("cannot read gate record: {error}")))?,
        None => None,
    };
    if let Some(record) = &record {
        validate_gate_record(record, gate)?;
    }

    let revision_commit = record
        .as_ref()
        .map(|record| record.revision_commit.clone())
        .unwrap_or_else(|| gate.revision.clone());
    let revision_source = service
        .source_fetch
        .source_at_revision(ctx.flake_path(), &revision_commit)
        .await
        .map_err(|error| {
            subject_unavailable(format!(
                "cannot read revision intents at `{revision_commit}`: {error}"
            ))
        })?;
    let revision_set = service
        .read_intent_set(&revision_source)
        .await
        .map_err(|error| {
            subject_unavailable(format!(
                "cannot read revision intents at `{revision_commit}`: {error}"
            ))
        })?;
    let revision_digest = intent_set_digest(&revision_set);

    let mut changed_ids = Vec::new();
    let (paths, basis) = if let Some(record) = &record {
        if revision_digest != record.intent_set_digest {
            return Err(evidence_mismatch(format!(
                "revision intent-set digest `{revision_digest}` does not match gate record `{}`",
                record.intent_set_digest
            )));
        }
        changed_ids = record.changed_ids.clone();
        let delta_paths = if !gate.base_unverified
            && record.base_commit == gate.base_revision
            && !record.base_commit.is_empty()
        {
            derive_delta_paths(&service, ctx, record, &revision_set).await?
        } else {
            None
        };
        match delta_paths {
            Some(paths) => (paths, ApplySubjectBasis::Delta),
            None => (
                all_revision_paths(&revision_set),
                ApplySubjectBasis::RevisionFull,
            ),
        }
    } else {
        (
            all_revision_paths(&revision_set),
            ApplySubjectBasis::RevisionFull,
        )
    };

    let systems: BTreeSet<String> = plan_hosts.iter().cloned().collect();
    let subject = policy_subject_with_inventory(&surface_id, systems, paths, inventory)?;
    Ok(ApplySubject {
        subject,
        gate_digest: gate.gate_digest.clone(),
        base_revision: gate.base_revision.clone(),
        revision: gate.revision.clone(),
        intent_set_digest: revision_digest,
        changed_ids,
        basis,
    })
}

fn validate_gate_record(record: &GateRecord, gate: &GitOpsPlanConfigGate) -> Result<(), ApiError> {
    if !record.verify_digest() {
        return Err(evidence_mismatch(format!(
            "stored gate record `{}` digest does not match its content",
            gate.gate_digest
        )));
    }
    if record.gate_digest != gate.gate_digest
        || record.revision_commit != gate.revision
        || record.base_commit != gate.base_revision
    {
        return Err(evidence_mismatch(
            "stored gate record does not match the plan config_gate binding",
        ));
    }
    if !record.decision.satisfied {
        return Err(evidence_mismatch("stored gate record is not satisfied"));
    }
    Ok(())
}

async fn derive_delta_paths(
    service: &crate::config_layer::ConfigLayerService,
    ctx: &OperationsContext,
    record: &GateRecord,
    revision_set: &IntentSet,
) -> Result<Option<BTreeSet<OptionPath>>, ApiError> {
    let base_source = match service
        .source_fetch
        .source_at_revision(ctx.flake_path(), &record.base_commit)
        .await
    {
        Ok(source) => source,
        Err(_) => return Ok(None),
    };
    let base_set = match service.read_intent_set(&base_source).await {
        Ok(set) => set,
        Err(_) => return Ok(None),
    };
    let delta = intent_set_delta(&base_set, revision_set);
    if delta_ids(&delta) != record.changed_ids {
        return Err(evidence_mismatch(format!(
            "changed intent ids {:?} do not match gate record {:?}",
            delta_ids(&delta),
            record.changed_ids
        )));
    }
    Ok(Some(delta.paths.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_layer::ConfigLayerService;
    use crate::context::AppContext;
    use async_trait::async_trait;
    use nod_domain::config_gate::{GateAccepts, GATE_SCHEMA_VERSION};
    use nod_domain::config_intent::{GateDecision, IntentDocument};
    use nod_domain::config_layer::{
        EvalEnvironment, EvalLimits, Observation, SourceState, SurfaceCapabilities, SurfaceQuery,
        SystemRef,
    };
    use nod_domain::config_workspace::EvidenceRecord;
    use nod_domain::gitops::SourceSnapshot;
    use nod_domain::host::BuilderHost;
    use nod_domain::ports::config_layer::{EvidenceStorePort, SourceFetchPort, SurfaceAdapterPort};
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::time::from_unix_secs;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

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

    #[derive(Default)]
    struct FakeSource {
        revisions: HashMap<String, IntentSet>,
        fail_base: bool,
    }

    fn source_state(revision: &str) -> SourceState {
        SourceState {
            snapshot: SourceSnapshot {
                revision: revision.to_string(),
                source_path: PathBuf::from(format!("/tmp/{revision}")),
                digest: None,
                pinned: true,
            },
            dirty: false,
            untracked_count: 0,
            untracked_included: false,
            tree: Some(format!("tree-{revision}")),
        }
    }

    #[async_trait]
    impl SourceFetchPort for FakeSource {
        async fn resolve_revision(&self, _: &Path, rev: &str) -> Result<String, NodError> {
            Ok(rev.to_string())
        }

        async fn source_at_revision(&self, _: &Path, rev: &str) -> Result<SourceState, NodError> {
            if self.fail_base && rev == "base" {
                return Err(NodError::config_layer(
                    "config.base_unavailable",
                    "base unavailable",
                ));
            }
            if !self.revisions.contains_key(rev) {
                return Err(NodError::config_layer(
                    "config.base_unavailable",
                    format!("revision {rev} unavailable"),
                ));
            }
            Ok(source_state(rev))
        }

        async fn working_tree_source(&self, _: &Path) -> Result<SourceState, NodError> {
            Ok(source_state("head"))
        }

        async fn read_intent_set(&self, source: &SourceState) -> Result<IntentSet, NodError> {
            self.revisions
                .get(&source.snapshot.revision)
                .cloned()
                .ok_or_else(|| {
                    NodError::config_layer(
                        "config.intent_invalid",
                        format!("no intents for {}", source.snapshot.revision),
                    )
                })
        }
    }

    struct FakeEvidence {
        record: Mutex<Option<GateRecord>>,
    }

    #[async_trait]
    impl EvidenceStorePort for FakeEvidence {
        async fn put(&self, _: &Path, _: &EvidenceRecord) -> Result<(), NodError> {
            Ok(())
        }
        async fn get(&self, _: &Path, _: &str) -> Result<Option<EvidenceRecord>, NodError> {
            Ok(None)
        }
        async fn remove(&self, _: &Path, _: &str) -> Result<(), NodError> {
            Ok(())
        }
        async fn get_gate(&self, _: &Path, digest: &str) -> Result<Option<GateRecord>, NodError> {
            Ok(self
                .record
                .lock()
                .unwrap()
                .clone()
                .filter(|record| record.gate_digest == digest))
        }
    }

    struct FakeSurface;

    #[async_trait]
    impl SurfaceAdapterPort for FakeSurface {
        fn surface_id(&self) -> &str {
            "nixos"
        }
        fn capabilities(&self) -> SurfaceCapabilities {
            SurfaceCapabilities {
                base_view: false,
                structural_marker: false,
                per_instance_origin: false,
                structured_types: true,
                hidden_systems: false,
            }
        }
        async fn eval_environment(&self, _: &SourceState) -> Result<EvalEnvironment, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn discover_systems(
            &self,
            _: &SourceState,
            _: &EvalEnvironment,
        ) -> Result<Vec<SystemRef>, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn query(
            &self,
            _: &SourceState,
            _: &SystemRef,
            _: &SurfaceQuery,
            _: &EvalEnvironment,
            _: bool,
        ) -> Result<Observation, NodError> {
            Err(NodError::internal("not used"))
        }
    }

    fn doc(id: &str, path: &str, value: bool) -> IntentDocument {
        let raw = serde_json::json!({
            "schema_version": 1,
            "id": id,
            "surface": "nixos",
            "scope": {"systems": ["alpha"]},
            "path": path.split('.').collect::<Vec<_>>(),
            "op": "set",
            "value": {"kind": "literal", "data": value},
            "reason": "test",
            "actor": "tester",
        });
        IntentDocument::from_json_value(&raw).unwrap()
    }

    fn intent_set(docs: Vec<IntentDocument>) -> IntentSet {
        IntentSet::from_documents(docs).unwrap()
    }

    fn base_and_revision() -> (IntentSet, IntentSet) {
        let base = intent_set(vec![
            doc("keep", "keep.opt", true),
            doc("boot", "boot.loader", false),
        ]);
        let revision = intent_set(vec![
            doc("keep", "keep.opt", true),
            doc("boot", "boot.loader", true),
            doc("svc", "services.nginx.enable", true),
        ]);
        (base, revision)
    }

    fn record_for(
        base: &str,
        revision: &str,
        revision_set: &IntentSet,
        changed_ids: Vec<String>,
    ) -> GateRecord {
        GateRecord {
            schema_version: GATE_SCHEMA_VERSION,
            base_commit: base.into(),
            base_tree: "base-tree".into(),
            revision_commit: revision.into(),
            revision_tree: "revision-tree".into(),
            loader_version: None,
            loader_digest: None,
            lock_digest: "none".into(),
            environment_digest: "env".into(),
            intent_set_digest: intent_set_digest(revision_set),
            changed_ids,
            in_scope_systems: vec!["alpha".into()],
            systems: Vec::new(),
            accepts: GateAccepts::default(),
            decision: GateDecision {
                required: Vec::new(),
                satisfied: true,
                blocking: Vec::new(),
            },
            created: from_unix_secs(1_700_000_000),
            actor: "tester".into(),
            gate_digest: String::new(),
        }
        .stamped()
    }

    fn gate_for(record: &GateRecord, base_unverified: bool) -> GitOpsPlanConfigGate {
        GitOpsPlanConfigGate {
            gate_digest: record.gate_digest.clone(),
            base_revision: record.base_commit.clone(),
            revision: record.revision_commit.clone(),
            base_unverified,
        }
    }

    fn inventory() -> Vec<HostEntity> {
        let mut alpha = HostEntity::new("alpha", "alpha", true);
        alpha.tags = vec!["edge".into()];
        alpha.roles = vec!["server".into()];
        vec![alpha]
    }

    fn flow(
        revisions: HashMap<String, IntentSet>,
        record: Option<GateRecord>,
        fail_base: bool,
    ) -> OperationsContext {
        let source = FakeSource {
            revisions,
            fail_base,
        };
        let service = ConfigLayerService::new(
            Arc::new(source),
            vec![Arc::new(FakeSurface)],
            "nod/intents",
            EvalLimits::default(),
        )
        .with_evidence_store(Arc::new(FakeEvidence {
            record: Mutex::new(record),
        }));
        let app = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_config_layer(Arc::new(service));
        OperationsContext::new(Arc::new(app), Path::new("/repo"))
    }

    fn revisions() -> HashMap<String, IntentSet> {
        let (base, revision) = base_and_revision();
        HashMap::from([("base".to_string(), base), ("rev".to_string(), revision)])
    }

    fn paths(subject: &ApplySubject) -> Vec<String> {
        subject
            .subject
            .paths
            .iter()
            .map(|path| path.display_dotted())
            .collect()
    }

    #[tokio::test]
    async fn derive_apply_subject_uses_delta_when_base_is_verified() {
        let revisions = revisions();
        let revision_set = revisions.get("rev").unwrap();
        let revision_digest = intent_set_digest(revision_set);
        let record = record_for(
            "base",
            "rev",
            revision_set,
            vec!["boot".into(), "svc".into()],
        );
        let gate = gate_for(&record, false);
        let ctx = flow(revisions.clone(), Some(record), false);
        let subject = derive_apply_subject(&ctx, &gate, &["alpha".to_string()], &inventory())
            .await
            .unwrap();
        assert_eq!(subject.basis, ApplySubjectBasis::Delta);
        assert_eq!(subject.basis.as_str(), "delta");
        assert_eq!(subject.subject.surface, "nixos");
        assert_eq!(subject.subject.systems.len(), 1);
        assert_eq!(subject.subject.systems[0].name, "alpha");
        assert_eq!(subject.subject.systems[0].tags, vec!["edge".to_string()]);
        assert_eq!(subject.subject.systems[0].roles, vec!["server".to_string()]);
        assert_eq!(
            paths(&subject),
            vec![
                "boot.loader".to_string(),
                "services.nginx.enable".to_string()
            ]
        );
        assert_eq!(
            subject.changed_ids,
            vec!["boot".to_string(), "svc".to_string()]
        );
        assert_eq!(subject.gate_digest, gate.gate_digest);
        assert_eq!(subject.intent_set_digest, revision_digest);
    }

    #[tokio::test]
    async fn derive_apply_subject_falls_back_to_revision_full() {
        let revisions = revisions();
        let revision_set = revisions.get("rev").unwrap();
        let record = record_for(
            "base",
            "rev",
            revision_set,
            vec!["boot".into(), "svc".into()],
        );
        let gate = gate_for(&record, true);
        let ctx = flow(revisions.clone(), Some(record.clone()), false);
        let subject = derive_apply_subject(&ctx, &gate, &["alpha".to_string()], &inventory())
            .await
            .unwrap();
        assert_eq!(subject.basis, ApplySubjectBasis::RevisionFull);
        assert_eq!(
            paths(&subject),
            vec![
                "boot.loader".to_string(),
                "keep.opt".to_string(),
                "services.nginx.enable".to_string()
            ]
        );
        assert_eq!(subject.changed_ids, record.changed_ids);

        // A verified binding whose base cannot be materialized also falls back.
        let gate = gate_for(&record, false);
        let ctx = flow(revisions.clone(), Some(record.clone()), true);
        let subject = derive_apply_subject(&ctx, &gate, &["alpha".to_string()], &inventory())
            .await
            .unwrap();
        assert_eq!(subject.basis, ApplySubjectBasis::RevisionFull);

        // A missing gate record falls back to all revision paths without
        // claiming changed ids.
        let missing_gate = GitOpsPlanConfigGate {
            gate_digest: "a".repeat(64),
            base_revision: "base".into(),
            revision: "rev".into(),
            base_unverified: false,
        };
        let ctx = flow(revisions, None, false);
        let subject =
            derive_apply_subject(&ctx, &missing_gate, &["alpha".to_string()], &inventory())
                .await
                .unwrap();
        assert_eq!(subject.basis, ApplySubjectBasis::RevisionFull);
        assert!(subject.changed_ids.is_empty());
        assert_eq!(
            paths(&subject),
            vec![
                "boot.loader".to_string(),
                "keep.opt".to_string(),
                "services.nginx.enable".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn derive_apply_subject_refuses_evidence_mismatch_and_missing_inventory() {
        let revisions = revisions();
        let revision_set = revisions.get("rev").unwrap().clone();

        // Revision digest mismatch.
        let mut bad_digest = record_for(
            "base",
            "rev",
            &revision_set,
            vec!["boot".into(), "svc".into()],
        );
        bad_digest.intent_set_digest = "wrong".into();
        let bad_digest = bad_digest.stamped();
        let gate = gate_for(&bad_digest, false);
        let ctx = flow(revisions.clone(), Some(bad_digest), false);
        let error = derive_apply_subject(&ctx, &gate, &["alpha".to_string()], &inventory())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "config.evidence_mismatch");

        // Changed ids mismatch.
        let bad_ids = record_for("base", "rev", &revision_set, vec!["other".into()]);
        let gate = gate_for(&bad_ids, false);
        let ctx = flow(revisions.clone(), Some(bad_ids), false);
        let error = derive_apply_subject(&ctx, &gate, &["alpha".to_string()], &inventory())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "config.evidence_mismatch");

        // Stored record digest tamper.
        let mut tampered = record_for(
            "base",
            "rev",
            &revision_set,
            vec!["boot".into(), "svc".into()],
        );
        tampered.changed_ids.push("injected".into());
        let gate = gate_for(&tampered, false);
        let ctx = flow(revisions.clone(), Some(tampered), false);
        let error = derive_apply_subject(&ctx, &gate, &["alpha".to_string()], &inventory())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "config.evidence_mismatch");

        // Missing inventory fails closed.
        let ok = record_for(
            "base",
            "rev",
            &revision_set,
            vec!["boot".into(), "svc".into()],
        );
        let gate = gate_for(&ok, false);
        let ctx = flow(revisions.clone(), Some(ok), false);
        let error = derive_apply_subject(&ctx, &gate, &["alpha".to_string()], &[])
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "config.policy_subject_unavailable");

        // Plan binding does not match the stored record.
        let ok = record_for(
            "base",
            "rev",
            &revision_set,
            vec!["boot".into(), "svc".into()],
        );
        let mut mismatched = gate_for(&ok, false);
        mismatched.revision = "other".into();
        let ctx = flow(revisions.clone(), Some(ok), false);
        let error = derive_apply_subject(&ctx, &mismatched, &["alpha".to_string()], &inventory())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "config.evidence_mismatch");
    }
}
