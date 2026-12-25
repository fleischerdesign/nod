//! Local Iroh integration test for distributed-build graph/artifact transfer
//! over the existing artifact plane (loopback endpoints, no relays).

use std::collections::BTreeMap;
use std::sync::Arc;

use nod_application::artifacts::ArtifactService;
use nod_domain::artifact::ArtifactTrustPolicy;
use nod_domain::build::descriptor::{
    ActionKind, BuildRequirements, BuildSystemId, OutputName, PlatformLabel,
};
use nod_domain::build::model::{
    ActionEnvelope, BuildGraph, BuildOutputSpec, BuildStep, OutputRef, SourcePin,
};
use nod_domain::build::StepId;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::IrohTransportConfig;
use nod_domain::ports::build::BuildArtifactTransferPort;
use nod_domain::ports::transport::TransportPort;
use nod_infrastructure::artifacts::{
    IrohArtifactDataPlane, LocalArtifactCache, LocalNixStoreAdapter, ARTIFACT_BLOBS_ALPN,
};
use nod_infrastructure::build::{LocalBuildArtifactTransfer, RemoteBuildArtifactTransfer};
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

fn sample_graph() -> BuildGraph {
    let adapter = BuildSystemId::parse("fake").unwrap();
    let step = BuildStep {
        id: StepId::parse("leaf").unwrap(),
        action: ActionEnvelope::new(
            adapter.clone(),
            ActionKind::parse("fake.action").unwrap(),
            1,
            b"leaf-payload".to_vec(),
        )
        .unwrap(),
        inputs: Vec::new(),
        depends_on: Vec::new(),
        outputs: vec![BuildOutputSpec {
            name: OutputName::parse("out").unwrap(),
            expected_identity: None,
            verification_hints: BTreeMap::new(),
        }],
        requirements: BuildRequirements::for_platform(PlatformLabel::parse("linux").unwrap()),
        metadata: BTreeMap::new(),
    };
    BuildGraph::new(
        SourcePin::pinned("rev-1", None, Some("path:/src".into())).unwrap(),
        adapter,
        "1",
        1,
        vec![step],
        vec![OutputRef {
            step_id: StepId::parse("leaf").unwrap(),
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn graph_document_transfers_between_nodes_over_iroh_artifact_plane() {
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
    let (source_transport, source_key) = bind_endpoint(141).await;
    let (target_transport, target_key) = bind_endpoint(142).await;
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

    let source_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(temp.path().join("source-store")),
        temp.path().join("source-gcroots"),
    ));
    let target_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(temp.path().join("target-store")),
        temp.path().join("target-gcroots"),
    ));
    let source_service = Arc::new(
        ArtifactService::new(source_cache.clone(), source_cache.clone(), source_nix)
            .with_signer(Arc::new(source_key.clone()))
            .with_source(source_plane.clone())
            .with_local_ticket(source_transport.ticket().unwrap().encode().unwrap())
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: vec![target_key.node_id()],
                require_manifest_signature: true,
                ..ArtifactTrustPolicy::default()
            }),
    );
    let target_service = Arc::new(
        ArtifactService::new(target_cache.clone(), target_cache.clone(), target_nix)
            .with_signer(Arc::new(target_key.clone()))
            .with_source(target_plane.clone())
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: vec![source_key.node_id()],
                require_manifest_signature: true,
                ..ArtifactTrustPolicy::default()
            }),
    );

    let source = RemoteBuildArtifactTransfer::new(LocalBuildArtifactTransfer::new(
        temp.path().join("source-shared"),
    ))
    .with_artifacts(source_service);
    let target = RemoteBuildArtifactTransfer::new(LocalBuildArtifactTransfer::new(
        temp.path().join("target-shared"),
    ))
    .with_artifacts(target_service.clone());
    let fresh_target = RemoteBuildArtifactTransfer::new(LocalBuildArtifactTransfer::new(
        temp.path().join("fresh-target-shared"),
    ))
    .with_artifacts(target_service);

    let graph = sample_graph();
    let reference = source.put_graph(&graph).await.unwrap();
    assert!(reference.manifest_hash.is_some());
    assert!(reference.source_ticket.is_some());
    let fetched = target
        .fetch_graph(&graph.digest, Some(&reference))
        .await
        .unwrap();
    assert_eq!(fetched.digest, graph.digest);
    assert_eq!(fetched.steps.len(), 1);
    assert_eq!(fetched.steps[0].id, graph.steps[0].id);

    // A tampered reference digest/content is rejected typed, never accepted.
    let mut tampered = reference.clone();
    tampered.content_hash = nod_domain::artifact::ArtifactHash::of_bytes(b"other");
    assert!(fresh_target
        .fetch_graph(&graph.digest, Some(&tampered))
        .await
        .is_err());

    source_transport.close().await.unwrap();
    target_transport.close().await.unwrap();
}
