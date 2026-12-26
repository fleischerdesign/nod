//! Generic opaque artifact integration tests over the Iroh blobs data plane.
//! Store closures are covered by the store-path suites; this file proves only
//! generic content-addressed artifact export, manifest trust, chunk transfer,
//! idempotency and cache serving.

use std::sync::Arc;

use async_trait::async_trait;
use nod_application::artifacts::{ArtifactPullRequest, ArtifactService};
use nod_domain::artifact::{
    ArtifactCancellation, ArtifactFetchOutcome, ArtifactFetchReport, ArtifactHash, ArtifactSource,
    ArtifactTrustPolicy,
};
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::IrohTransportConfig;
use nod_domain::ports::artifact::{ArtifactCachePort, ArtifactSourcePort};
use nod_infrastructure::artifacts::{
    IrohArtifactDataPlane, LocalArtifactCache, ARTIFACT_BLOBS_ALPN,
};
use nod_infrastructure::identity_store::FileOperationJournalStore;
use nod_infrastructure::transport::{IrohBindOptions, IrohTransport};

async fn bind_endpoint(seed: u8) -> (Arc<IrohTransport>, NodeKeypair) {
    let keypair = NodeKeypair::from_secret_bytes([seed; 32]);
    let config = IrohTransportConfig {
        enabled: true,
        bind_addr: Some("127.0.0.1".into()),
        ipv4: true,
        ipv6: false,
        ..Default::default()
    };
    let transport = IrohTransport::bind_with_options(
        &config,
        &keypair,
        IrohBindOptions {
            additional_alpns: vec![ARTIFACT_BLOBS_ALPN.to_vec()],
            ..Default::default()
        },
    )
    .await
    .expect("bind loopback Iroh endpoint");
    (transport, keypair)
}

fn pull_request(
    ticket: &str,
    manifest_hash: Option<ArtifactHash>,
    key: Option<&str>,
) -> ArtifactPullRequest {
    ArtifactPullRequest {
        source: ArtifactSource::new("iroh", ticket).unwrap(),
        manifest: None,
        manifest_hash,
        idempotency_key: key.map(str::to_string),
        cancellation: ArtifactCancellation::new(),
        progress: None,
    }
}

#[tokio::test]
async fn generic_artifact_export_pull_verify_and_idempotent_replay_over_iroh() {
    let temp = tempfile::tempdir().unwrap();
    let source_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("source-cache"))
            .await
            .unwrap(),
    );
    let target_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("target-cache"))
            .await
            .unwrap(),
    );
    let (source_transport, source_key) = bind_endpoint(151).await;
    let (target_transport, target_key) = bind_endpoint(152).await;
    let source_plane = IrohArtifactDataPlane::new(
        source_cache.clone(),
        source_transport.endpoint(),
        vec![target_key.node_id()],
    );
    source_plane.attach(&source_transport).unwrap();
    let target_plane = IrohArtifactDataPlane::new(
        target_cache.clone(),
        target_transport.endpoint(),
        vec![source_key.node_id()],
    );
    target_plane.attach(&target_transport).unwrap();

    let source_service = Arc::new(
        ArtifactService::new(source_cache.clone(), source_cache.clone())
            .with_signer(Arc::new(source_key.clone()))
            .with_source(source_plane.clone())
            .with_local_ticket(source_transport.ticket().unwrap().encode().unwrap())
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: vec![target_key.node_id()],
                require_manifest_signature: true,
            }),
    );
    let journal_state = temp.path().join("journal-state");
    std::fs::create_dir_all(journal_state.join("private")).unwrap();
    let target_service = Arc::new(
        ArtifactService::new(target_cache.clone(), target_cache.clone())
            .with_signer(Arc::new(target_key.clone()))
            .with_source(target_plane)
            .with_journal(Arc::new(FileOperationJournalStore::for_state(
                &journal_state,
            )))
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: vec![source_key.node_id()],
                require_manifest_signature: true,
            }),
    );

    let payload = b"opaque-generic-artifact-payload".repeat(64);
    let served = source_service
        .export_bytes("graph-doc-1", &payload)
        .await
        .unwrap();
    assert_eq!(served.artifact_id, "graph-doc-1");
    assert_eq!(served.content_hash, ArtifactHash::of_bytes(&payload));
    assert_eq!(served.serving_node_id, source_key.node_id());
    let manifest_json = serde_json::to_string(&served.manifest).unwrap();
    assert!(!manifest_json.contains("nix"));
    assert!(!manifest_json.contains("closure"));

    let ticket = source_transport.ticket().unwrap().encode().unwrap();
    let report = target_service
        .pull(pull_request(
            &ticket,
            Some(served.manifest_hash),
            Some("pull-generic-1"),
        ))
        .await
        .unwrap();
    assert_eq!(report.artifact_id, "graph-doc-1");
    assert_eq!(report.content_hash, served.content_hash);
    assert_eq!(report.manifest_hash, served.manifest_hash);
    assert!(report.chunks_downloaded >= 1);
    assert!(report.bytes_downloaded >= payload.len() as u64);
    assert!(!report.idempotent_replay);
    let replay = target_service
        .pull(pull_request(
            &ticket,
            Some(served.manifest_hash),
            Some("pull-generic-1"),
        ))
        .await
        .unwrap();
    assert!(replay.idempotent_replay);

    let fetched = target_service
        .read_artifact_bytes("graph-doc-1", Some(&served.manifest_hash))
        .await
        .unwrap();
    assert_eq!(fetched, payload);
    let verified = target_service
        .pull_verified_manifest(pull_request(&ticket, Some(served.manifest_hash), None))
        .await
        .unwrap();
    assert_eq!(verified.content_hash, served.content_hash);

    // The target cache explicitly allowlists served content for generic peer
    // serving.
    let (served_artifacts, served_hashes) = target_service
        .serve_cached(&["graph-doc-1".into()], &[served.manifest_hash])
        .await
        .unwrap();
    assert_eq!(served_artifacts.len(), 1);
    assert!(served_hashes.contains(&served.manifest_hash));
    assert!(target_cache.is_servable(&served.manifest_hash));

    // An empty allowlist request is rejected typed.
    assert!(target_service.serve_cached(&[], &[]).await.is_err());

    // An untrusted target node cannot pull a signed manifest.
    let untrusted_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("untrusted-cache"))
            .await
            .unwrap(),
    );
    let untrusted_service = Arc::new(
        ArtifactService::new(untrusted_cache.clone(), untrusted_cache)
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: Vec::new(),
                require_manifest_signature: true,
            })
            .with_source(IrohArtifactDataPlane::new(
                Arc::new(
                    LocalArtifactCache::open(temp.path().join("untrusted-source-cache"))
                        .await
                        .unwrap(),
                ),
                target_transport.endpoint(),
                vec![source_key.node_id()],
            )),
    );
    assert!(untrusted_service
        .pull(pull_request(&ticket, Some(served.manifest_hash), None))
        .await
        .is_err());
}

struct NeverFetch;

#[async_trait]
impl ArtifactSourcePort for NeverFetch {
    fn transport(&self) -> &'static str {
        "iroh"
    }

    async fn fetch_blob(
        &self,
        _source: &ArtifactSource,
        _hash: &ArtifactHash,
        _max_bytes: u64,
        _cache: &Arc<dyn ArtifactCachePort>,
    ) -> Result<ArtifactFetchOutcome, nod_domain::errors::NodError> {
        Err(nod_domain::errors::NodError::artifact(
            "artifact.unavailable",
            "fetch must not be called before disk preflight",
        ))
    }

    async fn fetch_blobs(
        &self,
        _source: &ArtifactSource,
        _hashes: &[ArtifactHash],
        _concurrency: usize,
        _max_bytes: u64,
        _cache: &Arc<dyn ArtifactCachePort>,
        _cancel: &ArtifactCancellation,
        _progress: Option<nod_domain::artifact::ArtifactProgressCallback>,
    ) -> Result<ArtifactFetchReport, nod_domain::errors::NodError> {
        Err(nod_domain::errors::NodError::artifact(
            "artifact.unavailable",
            "fetch must not be called before disk preflight",
        ))
    }
}

#[tokio::test]
async fn generic_artifact_pull_preflights_disk_space_and_cancellation() {
    let temp = tempfile::tempdir().unwrap();
    let source_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("source-cache"))
            .await
            .unwrap(),
    );
    let key = NodeKeypair::from_secret_bytes([153; 32]);
    let source = ArtifactService::new(source_cache.clone(), source_cache.clone())
        .with_signer(Arc::new(key.clone()));
    let served = source
        .export_bytes("disk-check", b"generic payload bytes")
        .await
        .unwrap();

    let target_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("target-cache"))
            .await
            .unwrap()
            .with_free_space_override(1),
    );
    let target = ArtifactService::new(target_cache.clone(), target_cache.clone())
        .with_source(Arc::new(NeverFetch));
    let request = ArtifactPullRequest {
        source: ArtifactSource::new("iroh", "nod-iroh:v1:unused").unwrap(),
        manifest: Some(served.manifest.clone()),
        manifest_hash: Some(served.manifest_hash),
        idempotency_key: None,
        cancellation: ArtifactCancellation::new(),
        progress: None,
    };
    let error = target.pull(request.clone()).await.unwrap_err();
    assert!(
        matches!(error, nod_domain::errors::NodError::Artifact { ref code, .. } if code == "artifact.disk_space"),
        "{error:?}"
    );

    request.cancellation.cancel();
    let error = target.pull(request).await.unwrap_err();
    assert!(
        matches!(error, nod_domain::errors::NodError::Artifact { ref code, .. } if code == "artifact.cancelled"),
        "{error:?}"
    );
}
