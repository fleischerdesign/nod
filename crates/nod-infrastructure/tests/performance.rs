//! Ignored reproducible performance baseline for large iroh-blobs artifact
//! transfer. Run with:
//! `cargo test -p nod-infrastructure --test performance -- --ignored --nocapture`.

use std::sync::Arc;
use std::time::Instant;

use nod_domain::artifact::{ArtifactCancellation, ArtifactHash, ArtifactSource};
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::IrohTransportConfig;
use nod_domain::ports::artifact::{ArtifactCachePort, ArtifactSourcePort};
use nod_domain::ports::transport::TransportPort;
use nod_infrastructure::artifacts::{
    IrohArtifactDataPlane, LocalArtifactCache, ARTIFACT_BLOBS_ALPN,
};
use nod_infrastructure::transport::{IrohBindOptions, IrohTransport};

fn rss_kib() -> u64 {
    let raw = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    raw.lines()
        .find_map(|line| {
            line.strip_prefix("VmRSS:")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn large_iroh_blob_transfer_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let size = 16 * 1024 * 1024usize;
    let bytes: Vec<u8> = (0..size)
        .map(|index| ((index * 31 + 17) & 0xff) as u8)
        .collect();
    let hash = ArtifactHash::of_bytes(&bytes);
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
    source_cache.put_bytes(&hash, &bytes).await.unwrap();
    source_cache.allow_serving(&hash).await.unwrap();

    let config = IrohTransportConfig {
        enabled: true,
        bind_addr: Some("127.0.0.1".into()),
        ipv4: true,
        ipv6: false,
        port: 0,
        ..Default::default()
    };
    let source_key = NodeKeypair::from_secret_bytes([231; 32]);
    let target_key = NodeKeypair::from_secret_bytes([232; 32]);
    let options = IrohBindOptions {
        additional_alpns: vec![ARTIFACT_BLOBS_ALPN.to_vec()],
        ..Default::default()
    };
    let source_transport = IrohTransport::bind_with_options(&config, &source_key, options.clone())
        .await
        .unwrap();
    let target_transport = IrohTransport::bind_with_options(&config, &target_key, options)
        .await
        .unwrap();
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
    let target_cache_port: Arc<dyn ArtifactCachePort> = target_cache.clone();

    let rss_start = rss_kib();
    let ticket = source_transport.ticket().unwrap().encode().unwrap();
    let source = ArtifactSource::new("iroh", ticket).unwrap();
    let started = Instant::now();
    let report = target_plane
        .fetch_blobs(
            &source,
            &[hash],
            4,
            32 * 1024 * 1024,
            &target_cache_port,
            &ArtifactCancellation::new(),
            None,
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();
    let rss_end = rss_kib();
    assert_eq!(report.downloaded, 1);
    assert_eq!(report.bytes, size as u64);
    assert!(target_cache.has(&hash).await.unwrap());
    let received = target_cache.get_bytes(&hash, size as u64).await.unwrap();
    assert_eq!(received.len(), size);
    assert_eq!(ArtifactHash::of_bytes(&received), hash);

    let mib = size as f64 / (1024.0 * 1024.0);
    let report = serde_json::json!({
        "blob_bytes": size,
        "blob_mib": mib,
        "elapsed_ms": elapsed.as_secs_f64() * 1000.0,
        "throughput_mib_s": mib / elapsed.as_secs_f64(),
        "rss_delta_kib": rss_end.saturating_sub(rss_start),
        "rss_end_kib": rss_end,
    });
    println!("PERF_BLOB {}", serde_json::to_string(&report).unwrap());

    source_plane.shutdown().await;
    target_plane.shutdown().await;
    let _ = source_transport.close().await;
    let _ = target_transport.close().await;
    source_cache.shutdown().await;
    target_cache.shutdown().await;
}
