//! Real Nix store + iroh-blobs integration tests (custom local Nix store
//! roots, no root privileges required).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use async_trait::async_trait;
use nod_application::artifacts::{ArtifactPullRequest, ArtifactService};
use nod_domain::artifact::{
    ArtifactCancellation, ArtifactFetchOutcome, ArtifactFetchReport, ArtifactHash, ArtifactLimits,
    ArtifactProgressCallback, ArtifactSource, ArtifactTrustPolicy,
};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::{HttpCacheConfig, IrohTransportConfig};
use nod_domain::ports::artifact::{
    ArtifactCachePort, ArtifactSourcePort, GcRootLeasePort, NixStorePort,
};
use nod_domain::ports::transport::TransportPort;
use nod_infrastructure::artifacts::{
    HttpArtifactCache, IrohArtifactDataPlane, LocalArtifactCache, LocalNixStoreAdapter,
    ARTIFACT_BLOBS_ALPN,
};
use nod_infrastructure::identity_store::FileOperationJournalStore;
use nod_infrastructure::transport::{IrohBindOptions, IrohTransport};

fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn run(command: &mut Command) -> String {
    let output = command.output().expect("command runs");
    assert!(
        output.status.success(),
        "command failed: {command:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct NixFixture {
    _temp: TempDir,
    source_store: PathBuf,
    target_store: PathBuf,
    root: String,
    public_key: String,
    signing_key: PathBuf,
}

fn create_nix_fixture() -> NixFixture {
    let temp = tempfile::tempdir().unwrap();
    let source_store = temp.path().join("source-store");
    let target_store = temp.path().join("target-store");
    std::fs::create_dir_all(&source_store).unwrap();
    std::fs::create_dir_all(&target_store).unwrap();
    let base_file = temp.path().join("base.txt");
    std::fs::write(&base_file, b"base content for closure\n").unwrap();
    let base = run(Command::new("nix-store")
        .arg("--store")
        .arg(&source_store)
        .arg("--add")
        .arg(&base_file));
    let refs_file = temp.path().join("refs.json");
    std::fs::write(&refs_file, serde_json::to_vec(&vec![base.clone()]).unwrap()).unwrap();
    let dep_file = temp.path().join("dep.txt");
    std::fs::write(&dep_file, b"dependent content for closure\n").unwrap();
    let root = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--references-list-json")
        .arg(&refs_file)
        .arg("--name")
        .arg("nod-fixture-dep")
        .arg(&dep_file));
    let signing_key = temp.path().join("signing.key");
    let secret = run(Command::new("nix")
        .arg("key")
        .arg("generate-secret")
        .arg("--key-name")
        .arg("nod-test-1"));
    std::fs::write(&signing_key, secret).unwrap();
    let public_key = run(Command::new("nix")
        .arg("key")
        .arg("convert-secret-to-public")
        .stdin(std::fs::File::open(&signing_key).unwrap()));
    let _ = run(Command::new("nix")
        .arg("store")
        .arg("sign")
        .arg("--store")
        .arg(&source_store)
        .arg("--key-file")
        .arg(&signing_key)
        .arg(&base)
        .arg(&root));
    NixFixture {
        _temp: temp,
        source_store,
        target_store,
        root,
        public_key,
        signing_key,
    }
}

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

fn store_basename(path: &str) -> String {
    path.rsplit('/').next().unwrap().to_string()
}

fn limits() -> ArtifactLimits {
    ArtifactLimits {
        max_chunk_bytes: 128,
        max_parallel_pulls: 2,
        ..Default::default()
    }
}

#[tokio::test]
async fn real_nix_store_export_transfer_import_over_iroh_blobs() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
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
    let (source_transport, source_key) = bind_endpoint(41).await;
    let (target_transport, target_key) = bind_endpoint(42).await;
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
        Some(fixture.source_store.clone()),
        temp.path().join("source-gcroots"),
    ));
    let source_service =
        ArtifactService::new(source_cache.clone(), source_cache.clone(), source_nix)
            .with_signer(Arc::new(source_key.clone()))
            .with_limits(limits())
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: vec![target_key.node_id()],
                trusted_nix_public_keys: vec![fixture.public_key.clone()],
                require_manifest_signature: true,
                require_nix_signatures: true,
            });
    let served = source_service
        .export_store_path(&fixture.root, Some("fixture".into()), true, None)
        .await
        .unwrap();
    assert!(served.manifest.nix.is_some());
    assert!(served.chunks.len() > 1, "expected multiple chunks");
    // Real Nix signatures from `nix store sign` verify against the path
    // fingerprints (including the reference-bearing closure path).
    let mut signed_manifest = served.manifest.clone();
    for entry in &mut signed_manifest.nix.as_mut().unwrap().paths {
        entry.content_addressed = false;
    }
    ArtifactTrustPolicy {
        trusted_nodes: Vec::new(),
        trusted_nix_public_keys: vec![fixture.public_key.clone()],
        require_manifest_signature: false,
        require_nix_signatures: true,
    }
    .verify_nix_metadata(&signed_manifest)
    .expect("real Nix path signatures verify");

    let target_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(fixture.target_store.clone()),
        temp.path().join("target-gcroots"),
    ));
    let target_state = temp.path().join("target-state");
    std::fs::create_dir_all(target_state.join("private")).unwrap();
    let target_service = ArtifactService::new(
        target_cache.clone(),
        target_cache.clone(),
        target_nix.clone(),
    )
    .with_source(target_plane.clone())
    .with_journal(Arc::new(FileOperationJournalStore::for_state(
        &target_state,
    )))
    .with_limits(limits())
    .with_trust(ArtifactTrustPolicy {
        trusted_nodes: vec![source_key.node_id()],
        trusted_nix_public_keys: vec![fixture.public_key.clone()],
        require_manifest_signature: true,
        require_nix_signatures: true,
    });
    let ticket = source_transport.ticket().unwrap().encode().unwrap();
    let report = target_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("iroh", ticket).unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: Some("pull-fixture".into()),
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .expect("pull succeeds");
    assert_eq!(report.artifact_id, "fixture");
    assert_eq!(report.chunks_downloaded as usize, served.chunks.len());
    assert!(report.imported_paths.contains(&fixture.root));
    assert!(report.gc_root.is_some());
    let gc_root = report.gc_root.clone().unwrap();
    assert!(Path::new(&gc_root).is_symlink(), "gc root symlink exists");
    let target_path = fixture
        .target_store
        .join("nix")
        .join("store")
        .join(store_basename(&fixture.root));
    assert!(
        target_path.exists(),
        "store path imported at {}",
        target_path.display()
    );
    target_nix
        .verify_closure_complete(&fixture.root, &report.closure_paths)
        .await
        .unwrap();

    // Idempotent replay returns the recorded report without a new transfer.
    let replay = target_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new(
                "iroh",
                source_transport.ticket().unwrap().encode().unwrap(),
            )
            .unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: Some("pull-fixture".into()),
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .unwrap();
    assert!(replay.idempotent_replay);
    assert_eq!(replay.chunks_downloaded, report.chunks_downloaded);

    source_plane.shutdown().await;
    target_plane.shutdown().await;
    let _ = source_transport.close().await;
    let _ = target_transport.close().await;
    source_cache.shutdown().await;
    target_cache.shutdown().await;
    let _ = &fixture.signing_key;
}

#[tokio::test]
async fn iroh_serve_default_deny_and_partial_resume() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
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
    let (source_transport, source_key) = bind_endpoint(51).await;
    let (target_transport, target_key) = bind_endpoint(52).await;
    let (untrusted_transport, untrusted_key) = bind_endpoint(53).await;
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
    let untrusted_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("untrusted-cache"))
            .await
            .unwrap(),
    );
    let untrusted_plane = IrohArtifactDataPlane::new(
        untrusted_cache.clone(),
        untrusted_transport.endpoint(),
        vec![source_key.node_id()],
    );
    untrusted_plane.attach(&untrusted_transport).unwrap();

    let source_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(fixture.source_store.clone()),
        temp.path().join("source-gcroots"),
    ));
    let source_service =
        ArtifactService::new(source_cache.clone(), source_cache.clone(), source_nix)
            .with_signer(Arc::new(source_key.clone()))
            .with_limits(limits());
    // Export without publishing; allow manifest and all but the last chunk.
    let served = source_service
        .export_store_path(&fixture.root, Some("resume".into()), false, None)
        .await
        .unwrap();
    source_cache
        .allow_serving(&served.manifest_hash)
        .await
        .unwrap();
    for chunk in served.chunks.iter().take(served.chunks.len() - 1) {
        source_cache.allow_serving(&chunk.hash).await.unwrap();
    }

    let target_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(fixture.target_store.clone()),
        temp.path().join("target-gcroots"),
    ));
    let target_service =
        ArtifactService::new(target_cache.clone(), target_cache.clone(), target_nix)
            .with_source(target_plane.clone())
            .with_limits(limits())
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: vec![source_key.node_id()],
                trusted_nix_public_keys: vec![fixture.public_key.clone()],
                require_manifest_signature: true,
                require_nix_signatures: true,
            });
    let ticket = source_transport.ticket().unwrap().encode().unwrap();
    let failed = target_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("iroh", ticket.clone()).unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: None,
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(failed, NodError::Artifact { .. }),
        "unexpected: {failed:?}"
    );
    assert!(target_cache.has(&served.chunks[0].hash).await.unwrap());
    assert!(!target_cache
        .has(&served.chunks.last().unwrap().hash)
        .await
        .unwrap());

    // Allow the last chunk and resume; complete chunks are deduplicated.
    source_cache
        .allow_serving(&served.chunks.last().unwrap().hash)
        .await
        .unwrap();
    let report = target_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("iroh", ticket.clone()).unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: None,
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .expect("resumed pull succeeds");
    assert!(report.chunks_deduplicated >= 1);
    assert_eq!(
        report.chunks_downloaded as usize + report.chunks_deduplicated as usize,
        served.chunks.len()
    );

    // Untrusted peer is denied by the serving access-control handler.
    let untrusted_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(temp.path().join("untrusted-store")),
        temp.path().join("untrusted-gcroots"),
    ));
    let untrusted_cache2 = Arc::new(
        LocalArtifactCache::open(temp.path().join("untrusted-cache2"))
            .await
            .unwrap(),
    );
    let untrusted_cache3 = Arc::new(
        LocalArtifactCache::open(temp.path().join("untrusted-cache3"))
            .await
            .unwrap(),
    );
    let untrusted_service = ArtifactService::new(
        untrusted_cache2.clone(),
        untrusted_cache3.clone(),
        untrusted_nix,
    )
    .with_source(untrusted_plane.clone())
    .with_limits(limits())
    .with_trust(ArtifactTrustPolicy {
        trusted_nodes: vec![source_key.node_id()],
        trusted_nix_public_keys: vec![fixture.public_key.clone()],
        require_manifest_signature: true,
        require_nix_signatures: true,
    });
    let denied = untrusted_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("iroh", ticket).unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: None,
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(denied, NodError::Artifact { .. }),
        "unexpected: {denied:?}"
    );

    source_plane.shutdown().await;
    target_plane.shutdown().await;
    untrusted_plane.shutdown().await;
    let _ = source_transport.close().await;
    let _ = target_transport.close().await;
    let _ = untrusted_transport.close().await;
    source_cache.shutdown().await;
    target_cache.shutdown().await;
    untrusted_cache.shutdown().await;
    untrusted_cache2.shutdown().await;
    untrusted_cache3.shutdown().await;
    let _ = untrusted_key;
}

async fn spawn_http_cache_server(
    blobs: Arc<std::sync::RwLock<HashMap<String, Vec<u8>>>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else {
                        break;
                    };
                    let blobs = blobs.clone();
                    connections.spawn(async move {
                        let mut buffer = [0u8; 4096];
                        let read = stream.read(&mut buffer).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..read]);
                        let path = request
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("");
                        let response = if let Some(hash) = path.strip_prefix("/blobs/") {
                            match blobs.read().unwrap().get(hash).cloned() {
                                Some(body) => {
                                    let mut out = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    )
                                    .into_bytes();
                                    out.extend_from_slice(&body);
                                    out
                                }
                                None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                            }
                        } else {
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec()
                        };
                        let _ = stream.write_all(&response).await;
                        let _ = stream.shutdown().await;
                    });
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
        // Dropping the JoinSet aborts any connection still in flight.
        connections.abort_all();
    });
    (format!("http://{addr}"), task)
}

#[tokio::test]
async fn http_cache_adapter_and_pull_with_real_nix_store() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("source-cache"))
            .await
            .unwrap(),
    );
    let source_key = NodeKeypair::from_secret_bytes([61; 32]);
    let source_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(fixture.source_store.clone()),
        temp.path().join("source-gcroots"),
    ));
    let source_service =
        ArtifactService::new(source_cache.clone(), source_cache.clone(), source_nix)
            .with_signer(Arc::new(source_key.clone()))
            .with_limits(limits());
    let served = source_service
        .export_store_path(&fixture.root, Some("http-fixture".into()), false, None)
        .await
        .unwrap();
    let blobs = Arc::new(std::sync::RwLock::new(HashMap::new()));
    let manifest_bytes = source_cache
        .get_bytes(&served.manifest_hash, 1024 * 1024)
        .await
        .unwrap();
    let mut chunk_bytes = Vec::new();
    for chunk in &served.chunks {
        chunk_bytes.push((
            chunk.hash,
            source_cache
                .get_bytes(&chunk.hash, chunk.length)
                .await
                .unwrap(),
        ));
    }
    {
        let mut map = blobs.write().unwrap();
        map.insert(served.manifest_hash.to_hex(), manifest_bytes);
        for (hash, bytes) in chunk_bytes {
            map.insert(hash.to_hex(), bytes);
        }
    }
    let (base_url, server) = spawn_http_cache_server(blobs.clone()).await;
    let http = HttpArtifactCache::from_config(&HttpCacheConfig {
        base_url: base_url.clone(),
        timeout_secs: Some(5),
    })
    .unwrap();
    // Read-only cache port works for reads and rejects writes.
    let first_chunk = served.chunks[0].hash;
    assert!(http.has(&first_chunk).await.unwrap());
    let bytes = http
        .get_bytes(&first_chunk, first_chunk.to_hex().len() as u64 + 1024)
        .await
        .unwrap();
    assert_eq!(ArtifactHash::of_bytes(&bytes), first_chunk);
    assert!(http.put_bytes(&first_chunk, &bytes).await.is_err());

    let target_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("target-cache"))
            .await
            .unwrap(),
    );
    let target_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(fixture.target_store.clone()),
        temp.path().join("target-gcroots"),
    ));
    let target_service =
        ArtifactService::new(target_cache.clone(), target_cache.clone(), target_nix)
            .with_source(http)
            .with_limits(limits())
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: vec![source_key.node_id()],
                trusted_nix_public_keys: vec![fixture.public_key.clone()],
                require_manifest_signature: true,
                require_nix_signatures: true,
            });
    let report = target_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("http", base_url.clone()).unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: None,
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .expect("HTTP pull succeeds");
    assert_eq!(report.imported_paths.len(), 2);
    assert!(fixture
        .target_store
        .join("nix/store")
        .join(store_basename(&fixture.root))
        .exists());

    // Corrupted response is rejected by hash verification on a fresh target.
    {
        let mut map = blobs.write().unwrap();
        map.insert(served.chunks[0].hash.to_hex(), b"corrupted bytes".to_vec());
    }
    let bad_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("bad-cache"))
            .await
            .unwrap(),
    );
    let bad_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(temp.path().join("bad-store")),
        temp.path().join("bad-gcroots"),
    ));
    let bad_service = ArtifactService::new(bad_cache.clone(), bad_cache.clone(), bad_nix)
        .with_source(
            HttpArtifactCache::from_config(&HttpCacheConfig {
                base_url: base_url.clone(),
                timeout_secs: Some(5),
            })
            .unwrap(),
        )
        .with_limits(limits())
        .with_trust(ArtifactTrustPolicy {
            trusted_nodes: vec![source_key.node_id()],
            trusted_nix_public_keys: vec![fixture.public_key.clone()],
            require_manifest_signature: true,
            require_nix_signatures: true,
        });
    let corrupted = bad_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("http", base_url).unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: None,
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(corrupted, NodError::Artifact { .. }),
        "unexpected: {corrupted:?}"
    );
    bad_cache.shutdown().await;
    server.abort();
    let _ = server.await;
    source_cache.shutdown().await;
    target_cache.shutdown().await;
}

fn create_large_nix_fixture(size: usize) -> NixFixture {
    let temp = tempfile::tempdir().unwrap();
    let source_store = temp.path().join("source-store");
    let target_store = temp.path().join("target-store");
    std::fs::create_dir_all(&source_store).unwrap();
    std::fs::create_dir_all(&target_store).unwrap();
    let base_file = temp.path().join("large.bin");
    let mut bytes = Vec::with_capacity(size);
    let mut state = 0x9e3779b97f4a7c15u64;
    while bytes.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(size);
    std::fs::write(&base_file, &bytes).unwrap();
    let base = run(Command::new("nix-store")
        .arg("--store")
        .arg(&source_store)
        .arg("--add")
        .arg(&base_file));
    let refs_file = temp.path().join("refs.json");
    std::fs::write(&refs_file, serde_json::to_vec(&vec![base.clone()]).unwrap()).unwrap();
    let dep_file = temp.path().join("large-dep.bin");
    std::fs::write(&dep_file, b"large artifact dependent metadata\n").unwrap();
    let root = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--references-list-json")
        .arg(&refs_file)
        .arg("--name")
        .arg("nod-large-fixture")
        .arg(&dep_file));
    let signing_key = temp.path().join("signing.key");
    let secret = run(Command::new("nix")
        .arg("key")
        .arg("generate-secret")
        .arg("--key-name")
        .arg("nod-test-1"));
    std::fs::write(&signing_key, secret).unwrap();
    let public_key = run(Command::new("nix")
        .arg("key")
        .arg("convert-secret-to-public")
        .stdin(std::fs::File::open(&signing_key).unwrap()));
    let _ = run(Command::new("nix")
        .arg("store")
        .arg("sign")
        .arg("--store")
        .arg(&source_store)
        .arg("--key-file")
        .arg(&signing_key)
        .arg(&base)
        .arg(&root));
    NixFixture {
        _temp: temp,
        source_store,
        target_store,
        root,
        public_key,
        signing_key,
    }
}

#[tokio::test]
async fn large_artifact_transfer_handles_backpressure_and_resumes_after_cancel() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_large_nix_fixture(2 * 1024 * 1024);
    let temp = tempfile::tempdir().unwrap();
    let large_limits = ArtifactLimits {
        max_blob_bytes: 8 * 1024 * 1024,
        max_chunk_bytes: 64 * 1024,
        max_chunks: 256,
        max_parallel_pulls: 1,
        ..Default::default()
    };
    let source_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("large-source-cache"))
            .await
            .unwrap(),
    );
    let target_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("large-target-cache"))
            .await
            .unwrap(),
    );
    let (source_transport, source_key) = bind_endpoint(71).await;
    let (target_transport, target_key) = bind_endpoint(72).await;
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
        Some(fixture.source_store.clone()),
        temp.path().join("large-source-gcroots"),
    ));
    let source_service =
        ArtifactService::new(source_cache.clone(), source_cache.clone(), source_nix)
            .with_signer(Arc::new(source_key.clone()))
            .with_limits(large_limits.clone());
    let served = source_service
        .export_store_path(&fixture.root, Some("large".into()), true, None)
        .await
        .unwrap();
    assert!(served.chunks.len() >= 16, "expected many chunks");
    let target_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(fixture.target_store.clone()),
        temp.path().join("large-target-gcroots"),
    ));
    let target_service = ArtifactService::new(
        target_cache.clone(),
        target_cache.clone(),
        target_nix.clone(),
    )
    .with_source(target_plane.clone())
    .with_limits(large_limits)
    .with_trust(ArtifactTrustPolicy {
        trusted_nodes: vec![source_key.node_id()],
        trusted_nix_public_keys: vec![fixture.public_key.clone()],
        require_manifest_signature: true,
        require_nix_signatures: true,
    });
    let ticket = source_transport.ticket().unwrap().encode().unwrap();
    let cancel = ArtifactCancellation::new();
    let cancel_hook = cancel.clone();
    let first = target_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("iroh", ticket.clone()).unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: None,
            cancellation: cancel.clone(),
            progress: Some(Arc::new(
                move |event: nod_domain::artifact::ArtifactProgress| {
                    if event.phase == "fetch" {
                        cancel_hook.cancel();
                    }
                },
            )),
        })
        .await;
    assert!(
        first.is_err(),
        "cancelled transfer must not complete import"
    );
    let resumed = target_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("iroh", ticket).unwrap(),
            manifest: None,
            manifest_hash: Some(served.manifest_hash),
            idempotency_key: None,
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .expect("resumed large transfer succeeds");
    assert_eq!(resumed.chunks_total, served.chunks.len() as u32);
    assert!(
        resumed.chunks_deduplicated >= 1,
        "cancelled transfer kept chunks"
    );
    assert_eq!(
        resumed.chunks_downloaded as usize + resumed.chunks_deduplicated as usize,
        served.chunks.len()
    );
    assert_eq!(resumed.imported_paths.len(), 2);
    let imported = fixture
        .target_store
        .join("nix/store")
        .join(store_basename(&fixture.root));
    assert!(imported.exists());
    target_nix
        .verify_closure_complete(&fixture.root, &resumed.closure_paths)
        .await
        .unwrap();
    source_plane.shutdown().await;
    target_plane.shutdown().await;
    let _ = source_transport.close().await;
    let _ = target_transport.close().await;
    source_cache.shutdown().await;
    target_cache.shutdown().await;
}

struct InlineOnlySource;

#[async_trait]
impl ArtifactSourcePort for InlineOnlySource {
    fn transport(&self) -> &'static str {
        "iroh"
    }

    async fn fetch_blob(
        &self,
        _source: &ArtifactSource,
        _hash: &ArtifactHash,
        _max_bytes: u64,
        _cache: &Arc<dyn ArtifactCachePort>,
    ) -> Result<ArtifactFetchOutcome, NodError> {
        Err(NodError::artifact(
            "artifact.unavailable",
            "inline test source",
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
        _progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactFetchReport, NodError> {
        Err(NodError::artifact(
            "artifact.unavailable",
            "inline test source",
        ))
    }
}

#[tokio::test]
async fn disk_full_preflight_refuses_import_before_transfer() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("full-source-cache"))
            .await
            .unwrap(),
    );
    let source_key = NodeKeypair::from_secret_bytes([73; 32]);
    let source_nix = Arc::new(LocalNixStoreAdapter::new(
        Some(fixture.source_store.clone()),
        temp.path().join("full-source-gcroots"),
    ));
    let source_service =
        ArtifactService::new(source_cache.clone(), source_cache.clone(), source_nix)
            .with_signer(Arc::new(source_key.clone()))
            .with_limits(limits());
    let served = source_service
        .export_store_path(&fixture.root, Some("full".into()), false, None)
        .await
        .unwrap();
    let target_cache = Arc::new(
        LocalArtifactCache::open(temp.path().join("full-target-cache"))
            .await
            .unwrap(),
    );
    let target_nix = Arc::new(
        LocalNixStoreAdapter::new(
            Some(fixture.target_store.clone()),
            temp.path().join("full-target-gcroots"),
        )
        .with_free_space_override(0),
    );
    let target_service = ArtifactService::new(
        target_cache.clone(),
        target_cache.clone(),
        target_nix.clone(),
    )
    .with_source(Arc::new(InlineOnlySource))
    .with_limits(limits())
    .with_trust(ArtifactTrustPolicy {
        trusted_nodes: vec![source_key.node_id()],
        trusted_nix_public_keys: vec![fixture.public_key.clone()],
        require_manifest_signature: true,
        require_nix_signatures: true,
    });
    let error = target_service
        .pull(ArtifactPullRequest {
            source: ArtifactSource::new("iroh", "unused").unwrap(),
            manifest: Some(served.manifest.clone()),
            manifest_hash: None,
            idempotency_key: None,
            cancellation: ArtifactCancellation::new(),
            progress: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "artifact.disk_space"),
        "unexpected error: {error:?}"
    );
    let imported = fixture
        .target_store
        .join("nix/store")
        .join(store_basename(&fixture.root));
    assert!(!imported.exists(), "disk-full preflight must not import");
    target_cache.shutdown().await;
    source_cache.shutdown().await;
}

#[tokio::test]
async fn gc_root_lease_roots_derivation_paths_without_realising_them() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("gc-root-store");
    std::fs::create_dir_all(&store).unwrap();
    let drv = run(Command::new("nix-instantiate")
        .arg("--store")
        .arg(&store)
        .arg("--expr")
        .arg(
            "derivation { name = \"nod-gc-root-test\"; system = \"x86_64-linux\"; \
             builder = \"/bin/sh\"; args = [ \"-c\" \"exit 0\" ]; }",
        ));
    assert!(drv.ends_with(".drv"), "unexpected drv path: {drv}");
    let gc_roots = temp.path().join("gcroots");
    let adapter = LocalNixStoreAdapter::new(Some(store.clone()), gc_roots.clone());
    let lease = adapter
        .acquire_gc_root_lease("lease-root-test", std::slice::from_ref(&drv))
        .await
        .unwrap();
    assert_eq!(lease.entries.len(), 1);
    let root_link = PathBuf::from(&lease.entries[0].root_link);
    assert_eq!(std::fs::read_link(&root_link).unwrap(), Path::new(&drv));
    assert!(adapter.has_gc_root_lease(&lease).await.unwrap());
    let auto = store.join("nix/var/nix/gcroots/auto");
    let auto_links: Vec<PathBuf> = std::fs::read_dir(&auto)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert!(
        auto_links
            .iter()
            .any(|entry| std::fs::read_link(entry).ok().as_deref() == Some(root_link.as_path())),
        "expected indirect GC root in {}",
        auto.display()
    );
    adapter.release_gc_root_lease(&lease).await.unwrap();
    assert!(std::fs::symlink_metadata(&root_link).is_err());

    let missing = "/nix/store/00000000000000000000000000000000-missing";
    let error = adapter
        .acquire_gc_root_lease("lease-missing-test", &[missing.to_string()])
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "artifact.gc_root"),
        "unexpected error: {error:?}"
    );
    assert!(std::fs::read_dir(&gc_roots)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(true));
}
