//! Manual/ignored cache engine benchmark suite.
//!
//! Run with:
//! `cargo test -p nod-testkit --test cache_benchmark -- --ignored --nocapture`
//!
//! Measures cold/warm large-NAR push and pull, duplicate-content dedup ratio,
//! many small paths, a larger reference closure, concurrent fetch clients,
//! resident-memory deltas and loopback HTTP variant serving versus native
//! manifest/chunk fetch against the same cache service. Uses synthetic valid
//! NARs and an in-memory fake Nix import adapter so the numbers compare cache
//! engine/storage/HTTP behavior instead of Nix CLI process startup. Real Nix
//! import + stock HTTP/Iroh measurements are covered by the VM tests and the
//! ignored `cache_peer_iroh` direct/relay benchmark.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use nod_application::cache::{
    CacheOperationContext, CachePushRequest, CacheService, CacheServiceOptions,
};
use nod_application::cache_peer::{CacheFetchRequest, CachePeerService, CachePeerServiceOptions};
use nod_domain::cache::config::CacheStageConfig;
use nod_domain::cache::model::*;
use nod_domain::cache::nix::{store_path_hash, NixSha256};
use nod_domain::cache::peer::{CacheGcRootLease, CacheImportOutcome, CacheTier};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::cache::{
    CacheClockPort, CacheNixExportPort, CachePorts, CacheStoragePort, CacheUsageSinkPort,
    SystemCacheClock,
};
use nod_domain::ports::cache_peer::CacheStagingPort;
use nod_domain::time::from_unix_secs;
use nod_infrastructure::cache::{
    HttpAuthConfig, HttpBinaryCacheServer, HttpCacheServerConfig, LocalCacheStaging,
    LocalCacheStorage, RedbCacheIndex,
};
use nod_testkit::storage_conformance::nar_with_file;

struct NoUsage;
impl CacheUsageSinkPort for NoUsage {
    fn record(&self, _event: CacheUsageEvent) {}
}

#[derive(Default)]
struct BenchExport {
    present: Mutex<BTreeMap<String, StorePathMetadata>>,
    import_bytes: Mutex<u64>,
    import_paths: Mutex<u64>,
}

impl BenchExport {
    fn reset(&self) {
        self.present.lock().unwrap().clear();
        *self.import_bytes.lock().unwrap() = 0;
        *self.import_paths.lock().unwrap() = 0;
    }

    fn imported_bytes(&self) -> u64 {
        *self.import_bytes.lock().unwrap()
    }

    fn imported_paths(&self) -> u64 {
        *self.import_paths.lock().unwrap()
    }
}

#[async_trait]
impl CacheNixExportPort for BenchExport {
    async fn query_paths(
        &self,
        root: &str,
        _closure: bool,
    ) -> Result<Vec<StorePathMetadata>, NodError> {
        self.present
            .lock()
            .unwrap()
            .get(root)
            .cloned()
            .map(|metadata| vec![metadata])
            .ok_or_else(|| {
                NodError::artifact(
                    "cache.tier0.missing",
                    "benchmark export has no local store paths",
                )
            })
    }

    async fn export_nar(
        &self,
        _metadata: &StorePathMetadata,
        _destination: &Path,
        _limits: &CacheLimits,
    ) -> Result<(), NodError> {
        Err(NodError::artifact(
            "cache.tier0.missing",
            "benchmark export cannot export NARs",
        ))
    }

    async fn acquire_gc_root(&self, _store_path: &str) -> Result<CacheGcRootLease, NodError> {
        Err(NodError::artifact(
            "cache.tier0.missing",
            "benchmark export cannot lease paths",
        ))
    }

    async fn release_gc_root(&self, _lease: &CacheGcRootLease) -> Result<(), NodError> {
        Ok(())
    }

    async fn cleanup_stale_gc_roots(&self) -> Result<u64, NodError> {
        Ok(0)
    }

    async fn has_store_path(&self, store_path: &str) -> Result<bool, NodError> {
        Ok(self.present.lock().unwrap().contains_key(store_path))
    }

    async fn import_nar_manifest(
        &self,
        nar_path: &Path,
        manifest: &StorePathManifest,
        _trust: &CacheTrustPolicy,
        _limits: &CacheLimits,
    ) -> Result<CacheImportOutcome, NodError> {
        let bytes = tokio::fs::read(nar_path).await.map_err(|error| {
            NodError::artifact("cache.io", format!("cannot read staged NAR: {error}"))
        })?;
        if bytes.len() as u64 != manifest.nar_size {
            return Err(NodError::artifact(
                "cache.nar_size",
                "benchmark import NAR size mismatch",
            ));
        }
        self.present.lock().unwrap().insert(
            manifest.store_path.clone(),
            StorePathMetadata {
                store_path: manifest.store_path.clone(),
                nar_hash: manifest.nar_hash,
                nar_size: manifest.nar_size,
                references: manifest.references.clone(),
                deriver: manifest.deriver.clone(),
                ca: manifest.ca.clone(),
                signatures: manifest.sigs.clone(),
            },
        );
        *self.import_bytes.lock().unwrap() += bytes.len() as u64;
        *self.import_paths.lock().unwrap() += 1;
        Ok(CacheImportOutcome {
            root: manifest.store_path.clone(),
            imported_paths: vec![manifest.store_path.clone()],
            gc_root: format!("bench-gc-root-{}", manifest.store_path),
            already_present: false,
        })
    }

    async fn verify_closure_complete(
        &self,
        _root: &str,
        _expected_paths: &[String],
    ) -> Result<(), NodError> {
        Ok(())
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
        Ok(4 * 1024 * 1024 * 1024)
    }
}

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

fn pseudo_random_bytes(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.max(1);
    let mut out = Vec::with_capacity(length);
    while out.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(length);
    out
}

fn store_path(id: u64, label: &str) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut value = id + 1;
    let mut hash = Vec::with_capacity(32);
    for _ in 0..32 {
        hash.push(ALPHABET[(value % 32) as usize]);
        value /= 32;
    }
    hash.reverse();
    format!(
        "/nix/store/{}-bench-{label}",
        String::from_utf8(hash).unwrap()
    )
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn throughput_mib_s(bytes: u64, elapsed: std::time::Duration) -> f64 {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 {
        0.0
    } else {
        mib(bytes) / seconds
    }
}

fn ms(elapsed: std::time::Duration) -> f64 {
    elapsed.as_secs_f64() * 1000.0
}

#[allow(clippy::too_many_arguments)]
async fn push_nar(
    service: &CacheService,
    temp_dir: &Path,
    namespace: &CacheNamespace,
    path: &str,
    nar: &[u8],
    references: Vec<String>,
) -> CachePushOutcome {
    let nar_path = temp_dir.join(format!("push-{}.nar", purl_hash(path)));
    tokio::fs::write(&nar_path, nar).await.unwrap();
    let outcome = service
        .push_nar(CachePushRequest {
            namespace: namespace.clone(),
            store_path: path.to_string(),
            nar_path,
            source_compression: CacheCompression::None,
            source_file_hash: None,
            source_file_size: Some(nar.len() as u64),
            expected_nar_hash: Some(NixSha256::of_bytes(nar)),
            expected_nar_size: Some(nar.len() as u64),
            references,
            deriver: None,
            ca: None,
            sigs: Vec::new(),
            provenance: StorePathProvenance::default(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    outcome
}

fn purl_hash(path: &str) -> String {
    store_path_hash(path).unwrap().to_string()
}

async fn http_get_bytes(addr: std::net::SocketAddr, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response header terminator");
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, raw[header_end + 4..].to_vec())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn cache_engine_benchmark_suite() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let export = Arc::new(BenchExport::default());
    let clock: Arc<dyn CacheClockPort> = Arc::new(SystemCacheClock);
    let staging = Arc::new(
        LocalCacheStaging::open(
            temp.path().join("stage"),
            CacheStageConfig {
                max_bytes: 256 * 1024 * 1024,
                max_concurrent_transfers: 16,
                ..Default::default()
            },
            clock.clone(),
        )
        .unwrap(),
    );
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: Some(export.clone()),
        signer: None,
        key_state: None,
        clock,
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: None,
    };
    let limits = CacheLimits {
        max_nar_bytes: 64 * 1024 * 1024,
        max_chunk_bytes: 1024 * 1024,
        max_chunks: 100_000,
        max_manifest_bytes: 1024 * 1024,
        max_narinfo_bytes: 1024 * 1024,
        max_closure_paths: 2048,
    };
    let options = CacheServiceOptions {
        limits,
        chunking: ChunkingSpec {
            min: 32 * 1024,
            avg: 128 * 1024,
            max: 512 * 1024,
        },
        store_compression: CacheCompression::Zstd,
        store_level: Some(3),
        upload_txn_ttl_secs: 60,
        gc_grace_secs: 0,
    };
    let service = Arc::new(
        CacheService::new(ports, options)
            .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([77; 32]))),
    );
    let namespace = CacheNamespace::default();
    let record = CacheNamespaceRecord {
        namespace: namespace.clone(),
        chunk_pool: ChunkPoolMode::Isolated,
        quota: CacheQuota {
            max_bytes: 512 * 1024 * 1024,
            max_manifests: 10_000,
            max_chunks: 100_000,
            max_pins: 100,
        },
        trust: CacheTrustPolicy {
            require_manifest_signature: false,
            require_nix_signatures: false,
            allow_unsigned: true,
            require_closure_complete: true,
            ..Default::default()
        },
        default_compression: CacheCompression::Zstd,
        compression_level: Some(3),
        created_at: from_unix_secs(1_700_000_000),
    };
    service
        .configure_namespace(record, &CacheOperationContext::default())
        .await
        .unwrap();
    let peer = Arc::new(
        CachePeerService::new(
            service.clone(),
            staging.clone() as Arc<dyn CacheStagingPort>,
            None,
            None,
            CachePeerServiceOptions::default(),
        )
        .unwrap(),
    );
    let rss_base = rss_kib();

    // ---- Large NAR push cold / warm / duplicate dedup ----
    let large_bytes = 8 * 1024 * 1024usize;
    let large_payload = pseudo_random_bytes(large_bytes, 0x1234_5678_9abc_def0);
    let large_nar = nar_with_file("data.bin", &large_payload);
    let large_size = large_nar.len() as u64;
    let large_paths: Vec<String> = (0..4)
        .map(|index| store_path(index, &format!("large-{index}")))
        .collect();
    let rss_before_push = rss_kib();
    let started = Instant::now();
    let cold = push_nar(
        &service,
        temp.path(),
        &namespace,
        &large_paths[0],
        &large_nar,
        Vec::new(),
    )
    .await;
    let cold_elapsed = started.elapsed();
    let used_after_cold = service.status(&namespace, None).await.unwrap().used_bytes;
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "large_push_cold",
            "nar_bytes": large_size,
            "elapsed_ms": ms(cold_elapsed),
            "throughput_mib_s": throughput_mib_s(large_size, cold_elapsed),
            "chunks_total": cold.chunks_total,
            "chunks_written": cold.chunks_written,
            "bytes_stored": cold.bytes_stored,
            "used_bytes": used_after_cold,
            "rss_delta_kib": rss_kib().saturating_sub(rss_before_push),
        })
    );
    assert_eq!(cold.namespace, namespace);

    let started = Instant::now();
    let warm = push_nar(
        &service,
        temp.path(),
        &namespace,
        &large_paths[0],
        &large_nar,
        Vec::new(),
    )
    .await;
    let warm_elapsed = started.elapsed();
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "large_push_warm_idempotent",
            "nar_bytes": large_size,
            "elapsed_ms": ms(warm_elapsed),
            "throughput_mib_s": throughput_mib_s(large_size, warm_elapsed),
            "idempotent": warm.idempotent,
            "bytes_deduplicated": warm.bytes_deduplicated,
        })
    );
    assert!(warm.idempotent);

    let mut duplicate_outcomes = Vec::new();
    let duplicate_started = Instant::now();
    for path in &large_paths[1..] {
        duplicate_outcomes.push(
            push_nar(
                &service,
                temp.path(),
                &namespace,
                path,
                &large_nar,
                Vec::new(),
            )
            .await,
        );
    }
    let duplicate_elapsed = duplicate_started.elapsed();
    let status_after_duplicates = service.status(&namespace, None).await.unwrap();
    let logical_bytes = large_size * large_paths.len() as u64;
    let physical_delta = status_after_duplicates
        .used_bytes
        .saturating_sub(used_after_cold);
    let dedup_chunks: u64 = duplicate_outcomes
        .iter()
        .map(|outcome| outcome.chunks_deduplicated)
        .sum();
    let dedup_bytes: u64 = duplicate_outcomes
        .iter()
        .map(|outcome| outcome.bytes_deduplicated)
        .sum();
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "dedup_duplicate_paths",
            "paths": large_paths.len(),
            "logical_nar_bytes": logical_bytes,
            "used_bytes_after_duplicates": status_after_duplicates.used_bytes,
            "duplicate_physical_used_delta_bytes": physical_delta,
            "dedup_ratio_logical_over_total_used": logical_bytes as f64 / status_after_duplicates.used_bytes.max(1) as f64,
            "elapsed_ms": ms(duplicate_elapsed),
            "chunks_deduplicated": dedup_chunks,
            "bytes_deduplicated": dedup_bytes,
        })
    );

    // ---- Large pull cold (fresh target) and warm (local-store skip) ----
    export.reset();
    let rss_before_pull = rss_kib();
    let started = Instant::now();
    let cold_pull = peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: large_paths[0].clone(),
            closure: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let cold_pull_elapsed = started.elapsed();
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "large_pull_cold",
            "nar_bytes": large_size,
            "elapsed_ms": ms(cold_pull_elapsed),
            "throughput_mib_s": throughput_mib_s(large_size, cold_pull_elapsed),
            "imported_paths": cold_pull.imported_paths.len(),
            "chunks_fetched": cold_pull.chunks_fetched,
            "bytes_fetched": cold_pull.bytes_fetched,
            "sources": cold_pull.sources.iter().map(|source| source.tier).collect::<Vec<_>>(),
            "imported_bytes": export.imported_bytes(),
            "rss_delta_kib": rss_kib().saturating_sub(rss_before_pull),
        })
    );
    assert_eq!(cold_pull.imported_paths, vec![large_paths[0].clone()]);
    assert_eq!(export.imported_bytes(), large_size);

    let started = Instant::now();
    let warm_pull = peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: large_paths[0].clone(),
            closure: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let warm_pull_elapsed = started.elapsed();
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "large_pull_warm_local_skip",
            "elapsed_ms": ms(warm_pull_elapsed),
            "already_present": warm_pull.already_present,
            "local_store_skips": warm_pull.local_store_skips,
            "bytes_skipped_local": warm_pull.bytes_skipped_local,
        })
    );
    assert!(warm_pull.already_present);

    // ---- Many small paths: push and fetch sequential ----
    let small_count = 200u64;
    let small_payload_len = 4 * 1024usize;
    let mut small_paths = Vec::with_capacity(small_count as usize);
    let mut small_nars = Vec::with_capacity(small_count as usize);
    for index in 0..small_count {
        let path = store_path(1000 + index, &format!("small-{index}"));
        let payload = pseudo_random_bytes(small_payload_len, 0x51a0_0000 + index);
        let nar = nar_with_file("small.txt", &payload);
        small_paths.push(path);
        small_nars.push(nar);
    }
    let small_total_bytes: u64 = small_nars.iter().map(|nar| nar.len() as u64).sum();
    let rss_before_small = rss_kib();
    let started = Instant::now();
    for (path, nar) in small_paths.iter().zip(small_nars.iter()) {
        push_nar(&service, temp.path(), &namespace, path, nar, Vec::new()).await;
    }
    let small_push_elapsed = started.elapsed();
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "many_small_paths_push",
            "paths": small_count,
            "total_bytes": small_total_bytes,
            "elapsed_ms": ms(small_push_elapsed),
            "avg_ms_per_path": ms(small_push_elapsed) / small_count as f64,
            "ops_per_s": small_count as f64 / small_push_elapsed.as_secs_f64(),
            "throughput_mib_s": throughput_mib_s(small_total_bytes, small_push_elapsed),
            "rss_delta_kib": rss_kib().saturating_sub(rss_before_small),
        })
    );

    export.reset();
    let small_fetch_count = 100usize;
    let started = Instant::now();
    for path in &small_paths[..small_fetch_count] {
        peer.fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: path.clone(),
            closure: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    }
    let small_fetch_elapsed = started.elapsed();
    let small_fetched_bytes = small_nars[..small_fetch_count]
        .iter()
        .map(|nar| nar.len() as u64)
        .sum::<u64>();
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "many_small_paths_fetch",
            "paths": small_fetch_count,
            "total_bytes": small_fetched_bytes,
            "elapsed_ms": ms(small_fetch_elapsed),
            "avg_ms_per_path": ms(small_fetch_elapsed) / small_fetch_count as f64,
            "ops_per_s": small_fetch_count as f64 / small_fetch_elapsed.as_secs_f64(),
            "throughput_mib_s": throughput_mib_s(small_fetched_bytes, small_fetch_elapsed),
            "imported_bytes": export.imported_bytes(),
            "imported_paths": export.imported_paths(),
        })
    );

    // ---- Larger closure: chained references, closure fetch ----
    let closure_count = 64u64;
    let closure_payload_len = 64 * 1024usize;
    let mut closure_paths = Vec::with_capacity(closure_count as usize);
    let mut closure_refs = Vec::with_capacity(closure_count as usize);
    let mut previous: Option<String> = None;
    for index in 0..closure_count {
        let path = store_path(3000 + index, &format!("closure-{index}"));
        let payload = pseudo_random_bytes(closure_payload_len, 0xc105_0000 + index);
        let nar = nar_with_file("data.bin", &payload);
        let references = previous.iter().cloned().collect::<Vec<_>>();
        push_nar(
            &service,
            temp.path(),
            &namespace,
            &path,
            &nar,
            references.clone(),
        )
        .await;
        closure_refs.push(references);
        previous = Some(path.clone());
        closure_paths.push(path);
    }
    let closure_root = closure_paths.last().unwrap().clone();
    export.reset();
    let closure_bytes: u64 = (0..closure_count)
        .map(|index| {
            nar_with_file(
                "data.bin",
                &pseudo_random_bytes(closure_payload_len, 0xc105_0000 + index),
            )
            .len() as u64
        })
        .sum();
    let started = Instant::now();
    let closure_fetch = peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: closure_root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let closure_elapsed = started.elapsed();
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "large_closure_fetch",
            "paths": closure_count,
            "total_bytes": closure_bytes,
            "elapsed_ms": ms(closure_elapsed),
            "throughput_mib_s": throughput_mib_s(closure_bytes, closure_elapsed),
            "imported_paths": closure_fetch.imported_paths.len(),
            "chunks_fetched": closure_fetch.chunks_fetched,
            "local_store_skips": closure_fetch.local_store_skips,
            "imported_bytes": export.imported_bytes(),
        })
    );
    assert_eq!(closure_fetch.imported_paths.len(), closure_count as usize);

    // ---- Concurrent clients versus sequential baseline ----
    let concurrent_paths_count = 32usize;
    let concurrent_clients = 8usize;
    let concurrent_payload_len = 256 * 1024usize;
    let mut concurrent_paths = Vec::with_capacity(concurrent_paths_count);
    let mut concurrent_bytes_total = 0u64;
    for index in 0..concurrent_paths_count {
        let path = store_path(5000 + index as u64, &format!("concurrent-{index}"));
        let payload = pseudo_random_bytes(concurrent_payload_len, 0xc0c0_0000 + index as u64);
        let nar = nar_with_file("data.bin", &payload);
        concurrent_bytes_total += nar.len() as u64;
        push_nar(&service, temp.path(), &namespace, &path, &nar, Vec::new()).await;
        concurrent_paths.push(path);
    }
    export.reset();
    let started = Instant::now();
    for path in &concurrent_paths {
        peer.fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: path.clone(),
            closure: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    }
    let sequential_elapsed = started.elapsed();
    export.reset();
    let rss_before_concurrent = rss_kib();
    let started = Instant::now();
    let mut tasks = Vec::new();
    for chunk in concurrent_paths.chunks(concurrent_paths_count / concurrent_clients) {
        let paths = chunk.to_vec();
        let peer = peer.clone();
        let namespace = namespace.clone();
        tasks.push(tokio::spawn(async move {
            for path in paths {
                peer.fetch(CacheFetchRequest {
                    namespace: namespace.clone(),
                    store_path: path,
                    closure: false,
                    context: CacheOperationContext::default(),
                })
                .await
                .unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let concurrent_elapsed = started.elapsed();
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "concurrent_clients",
            "paths": concurrent_paths_count,
            "clients": concurrent_clients,
            "total_bytes": concurrent_bytes_total,
            "sequential_ms": ms(sequential_elapsed),
            "sequential_mib_s": throughput_mib_s(concurrent_bytes_total, sequential_elapsed),
            "concurrent_ms": ms(concurrent_elapsed),
            "concurrent_mib_s": throughput_mib_s(concurrent_bytes_total, concurrent_elapsed),
            "speedup": sequential_elapsed.as_secs_f64() / concurrent_elapsed.as_secs_f64(),
            "rss_delta_kib": rss_kib().saturating_sub(rss_before_concurrent),
            "imported_paths": export.imported_paths(),
        })
    );

    // ---- Loopback HTTP variant GET versus native chunk fetch ----
    let (_, variant) = service
        .resolve_narinfo(
            &namespace,
            store_path_hash(&large_paths[0]).unwrap(),
            Some(CacheCompression::Zstd),
            &CacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let url = format!("/{}", variant.url);
    let auth = HttpAuthConfig::new(Vec::new(), false, None).unwrap();
    let server_config = HttpCacheServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        namespace: namespace.clone(),
        read_policy: nod_domain::cache::config::CacheHttpReadPolicy::Public,
        priority: 30,
        max_body_bytes: 64 * 1024 * 1024,
        rate_limit_per_sec: 0,
        max_concurrent_requests: 32,
        staging_ttl_secs: 60,
    };
    let storage_port: Arc<dyn CacheStoragePort> = storage.clone();
    let http = HttpBinaryCacheServer::start(server_config, service.clone(), storage_port, auth)
        .await
        .unwrap();
    let addr = http.local_addr();
    // Warm connection/path handling once, then measure three loopback GETs.
    let (status, _) = http_get_bytes(addr, &url).await;
    assert_eq!(status, 200);
    let mut http_times = Vec::new();
    let mut http_wire_bytes = 0u64;
    for _ in 0..3 {
        let started = Instant::now();
        let (status, body) = http_get_bytes(addr, &url).await;
        let elapsed = started.elapsed();
        assert_eq!(status, 200);
        http_wire_bytes = body.len() as u64;
        http_times.push(elapsed);
    }
    let http_avg = http_times.iter().sum::<std::time::Duration>() / http_times.len() as u32;
    export.reset();
    let mut native_times = Vec::new();
    for _ in 0..3 {
        export.reset();
        let started = Instant::now();
        peer.fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: large_paths[0].clone(),
            closure: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
        native_times.push(started.elapsed());
    }
    let native_avg = native_times.iter().sum::<std::time::Duration>() / native_times.len() as u32;
    println!(
        "CACHE_BENCH {}",
        serde_json::json!({
            "phase": "http_vs_native",
            "native_nar_bytes": large_size,
            "http_variant_wire_bytes": http_wire_bytes,
            "http_get_avg_ms": ms(http_avg),
            "http_variant_mib_s": throughput_mib_s(http_wire_bytes, http_avg),
            "http_uncompressed_mib_s": throughput_mib_s(large_size, http_avg),
            "native_fetch_avg_ms": ms(native_avg),
            "native_nar_mib_s": throughput_mib_s(large_size, native_avg),
            "rss_end_kib": rss_kib(),
            "rss_delta_from_base_kib": rss_kib().saturating_sub(rss_base),
        })
    );
    http.shutdown().await;

    // Keep the tier2 destination explicit in the report/test contract.
    assert!(cold_pull
        .sources
        .iter()
        .any(|source| source.tier == CacheTier::Tier2));
    assert_eq!(staging.stats().await.unwrap().used_bytes, 0);
    let _ = &closure_refs;
}
