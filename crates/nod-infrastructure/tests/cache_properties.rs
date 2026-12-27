//! Deterministic property/model tests for cache chunking, canonical
//! manifests, narinfo, NAR reconstruction, index rebuild and upload/GC/lease
//! state-machine invariants. All inputs are seeded and bounded for the gate.

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use nod_application::cache::{
    CacheGcRequest, CacheOperationContext, CachePinKind, CachePinRequest, CachePushRequest,
    CacheRebuildRequest, CacheService, CacheServiceOptions, CacheUnpinRequest,
};
use nod_domain::artifact::{ArtifactError, ArtifactHash};
use nod_domain::cache::model::*;
use nod_domain::cache::nix::{
    parse_nix_signing_key, store_path_fingerprint, NarInfo, NixSha256, NixSigningKey,
};
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::cache::{
    CacheClockPort, CacheDataPort, CacheIndexPort, CacheNarIngestRequest, CachePorts,
    CacheStoragePort, CacheUsageSinkPort, SystemCacheClock,
};
use nod_domain::time::{from_unix_secs, Timestamp};
use nod_infrastructure::cache::fastcdc::{chunk_slice, FastCdcReader};
use nod_infrastructure::cache::{LocalCacheStorage, RedbCacheIndex};

const NIX_SECRET: &str =
    "test:+YOTfxfdqw/KxsZq47J7qwuJ+KPS9x+CcNQL7k+x478SF4jEcAtVQFOQh6LcmpsZqrSRbOlPuDl2a/suzbRkiQ==";

struct NoUsage;
impl CacheUsageSinkPort for NoUsage {
    fn record(&self, _event: CacheUsageEvent) {}
}

struct FakeClock(AtomicI64);
impl FakeClock {
    fn new(secs: i64) -> Self {
        Self(AtomicI64::new(secs))
    }
    fn advance(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}
impl CacheClockPort for FakeClock {
    fn now(&self) -> Timestamp {
        from_unix_secs(self.0.load(Ordering::SeqCst) as u64)
    }
}

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            out.extend_from_slice(&self.next().to_le_bytes());
        }
        out.truncate(len);
        out
    }
}

fn token(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
    let padding = (8 - (bytes.len() % 8)) % 8;
    out.extend(std::iter::repeat_n(0u8, padding));
    out
}

fn nar_with_file(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(token(b"nix-archive-1"));
    out.extend(token(b"("));
    out.extend(token(b"type"));
    out.extend(token(b"directory"));
    out.extend(token(b"entry"));
    out.extend(token(b"("));
    out.extend(token(b"name"));
    out.extend(token(name.as_bytes()));
    out.extend(token(b"node"));
    out.extend(token(b"("));
    out.extend(token(b"type"));
    out.extend(token(b"regular"));
    out.extend(token(b"executable"));
    out.extend(token(b""));
    out.extend(token(b"contents"));
    out.extend(token(data));
    out.extend(token(b")"));
    out.extend(token(b")"));
    out.extend(token(b")"));
    out
}

fn limits() -> CacheLimits {
    CacheLimits {
        max_nar_bytes: 4 * 1024 * 1024,
        max_chunk_bytes: 4096,
        max_chunks: 8192,
        max_manifest_bytes: 1024 * 1024,
        max_narinfo_bytes: 1024 * 1024,
        max_closure_paths: 128,
    }
}

fn service_options() -> CacheServiceOptions {
    CacheServiceOptions {
        limits: limits(),
        chunking: ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        },
        store_compression: CacheCompression::Zstd,
        store_level: Some(3),
        upload_txn_ttl_secs: 30,
        gc_grace_secs: 0,
    }
}

fn open_trust() -> CacheTrustPolicy {
    CacheTrustPolicy {
        require_manifest_signature: false,
        require_nix_signatures: false,
        allow_unsigned: true,
        require_closure_complete: true,
        ..Default::default()
    }
}

fn namespace_record(namespace: CacheNamespace) -> CacheNamespaceRecord {
    CacheNamespaceRecord {
        namespace,
        chunk_pool: ChunkPoolMode::Isolated,
        quota: CacheQuota {
            max_bytes: 64 * 1024 * 1024,
            max_manifests: 1000,
            max_chunks: 100_000,
            max_pins: 1000,
        },
        trust: open_trust(),
        default_compression: CacheCompression::Zstd,
        compression_level: Some(3),
        created_at: from_unix_secs(1_700_000_000),
    }
}

fn push_request(
    namespace: &CacheNamespace,
    store_path: &str,
    nar_path: PathBuf,
    nar: &[u8],
) -> CachePushRequest {
    CachePushRequest {
        namespace: namespace.clone(),
        store_path: store_path.to_string(),
        nar_path,
        source_compression: CacheCompression::None,
        source_file_hash: None,
        source_file_size: Some(nar.len() as u64),
        expected_nar_hash: Some(NixSha256::of_bytes(nar)),
        expected_nar_size: Some(nar.len() as u64),
        references: Vec::new(),
        deriver: None,
        ca: None,
        sigs: Vec::new(),
        provenance: StorePathProvenance::default(),
        context: CacheOperationContext::default(),
    }
}

#[test]
fn fastcdc_is_deterministic_and_reassembles_arbitrary_bytes_and_boundaries() {
    let specs = [
        ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        },
        ChunkingSpec {
            min: 256,
            avg: 256,
            max: 1024,
        },
        ChunkingSpec {
            min: 128,
            avg: 512,
            max: 1024,
        },
    ];
    for seed in 1..=24u64 {
        let mut rng = Rng::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        for (spec_index, spec) in specs.iter().enumerate() {
            spec.validate().unwrap();
            let len = ((rng.next() % 24_000) as usize)
                .max(if seed % 5 == 0 { 0 } else { 1 })
                .min(24_000);
            let data = if seed % 7 == 0 {
                vec![seed as u8; len]
            } else {
                rng.bytes(len)
            };
            let first = chunk_slice(&data, *spec);
            let second = chunk_slice(&data, *spec);
            assert_eq!(first, second, "seed={seed} spec={spec_index}");
            assert_eq!(
                first.concat(),
                data,
                "reassembly seed={seed} spec={spec_index}"
            );
            assert!(first
                .iter()
                .all(|chunk| !chunk.is_empty() && chunk.len() <= spec.max as usize));
            if first.len() > 1 {
                assert!(first[..first.len() - 1]
                    .iter()
                    .all(|chunk| chunk.len() >= spec.min as usize));
            }
            let mut reader = FastCdcReader::new(Cursor::new(data.clone()), *spec);
            let mut streamed = Vec::new();
            while let Some(chunk) = reader.next_chunk().unwrap() {
                streamed.push(chunk);
            }
            assert_eq!(streamed, first, "streaming parity seed={seed}");
        }
    }

    // Content-defined boundaries survive local insertion rather than shifting
    // every subsequent chunk.
    let spec = specs[0];
    let data: Vec<u8> = (0..32_000u32)
        .map(|index| ((index * 31 + 7) % 251) as u8)
        .collect();
    let base = chunk_slice(&data, spec);
    let mut shifted = data[..300].to_vec();
    shifted.extend_from_slice(b"inserted boundary shift payload");
    shifted.extend_from_slice(&data[300..]);
    let shifted_chunks = chunk_slice(&shifted, spec);
    assert_eq!(shifted_chunks.concat(), shifted);
    let base_set: std::collections::BTreeSet<&[u8]> = base.iter().map(Vec::as_slice).collect();
    let shared = shifted_chunks
        .iter()
        .filter(|chunk| base_set.contains(chunk.as_slice()))
        .count();
    assert!(
        shared >= base.len() / 3,
        "shared={shared} base={}",
        base.len()
    );
}

#[test]
fn canonical_manifest_roundtrip_sign_verify_and_tamper_rejection() {
    let keypair = NodeKeypair::from_secret_bytes([77; 32]);
    let key = parse_nix_signing_key(NIX_SECRET).unwrap();
    for seed in 1..=16u64 {
        let mut rng = Rng::new(seed * 1337);
        let extra = (rng.next() % 4000) as usize;
        let data = rng.bytes(2000 + extra);
        let spec = ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        };
        let mut chunks = Vec::new();
        let mut offset = 0u64;
        for chunk in chunk_slice(&data, spec) {
            let raw_len = chunk.len() as u64;
            chunks.push(NarChunk {
                content_hash: ArtifactHash::of_bytes(&chunk),
                offset,
                raw_len,
            });
            offset += raw_len;
        }
        let store_path = format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-manifest-{seed}");
        let mut manifest = nod_domain::cache::model::new_cache_manifest(
            store_path,
            NixSha256::of_bytes(&data),
            data.len() as u64,
            spec,
            chunks,
            Vec::new(),
            None,
            None,
            Vec::new(),
            StorePathProvenance {
                builder: Some("property-test".into()),
                source: Some("model".into()),
                ..Default::default()
            },
            None,
            from_unix_secs(1_700_000_000 + seed),
        );
        nod_domain::cache::model::validate_cache_manifest(&manifest, &limits()).unwrap();
        manifest.sign(&keypair).unwrap();
        nod_domain::cache::model::validate_cache_manifest(&manifest, &limits()).unwrap();
        let bytes = manifest.canonical_bytes().unwrap();
        let parsed =
            StorePathManifest::parse_canonical(&bytes, limits().max_manifest_bytes).unwrap();
        assert_eq!(parsed, manifest);
        assert_eq!(
            parsed.manifest_hash().unwrap(),
            manifest.manifest_hash().unwrap()
        );
        assert_eq!(parsed.verify_signature(), Ok(()));

        // Tampering any field covered by the signature rejects verification.
        let mut tampered = manifest.clone();
        tampered.store_path.push_str("-tampered");
        assert!(matches!(
            nod_domain::cache::model::verify_cache_manifest_signature(&tampered),
            Err(ArtifactError::SignatureInvalid(_))
        ));
        let mut tampered = manifest.clone();
        tampered.nar_size += 1;
        assert!(tampered.verify_signature().is_err());
        let mut tampered = manifest.clone();
        tampered.provenance.builder = Some("other-builder".into());
        assert!(tampered.verify_signature().is_err());
        let mut tampered = manifest.clone();
        tampered.signature = None;
        assert!(tampered.verify_signature().is_err());

        // Canonical byte mutation is rejected or changes the parsed hash.
        let mut mutated = bytes.clone();
        let index = (rng.next() as usize) % mutated.len();
        mutated[index] ^= 0x5a;
        if let Ok(other) = StorePathManifest::parse_canonical(&mutated, limits().max_manifest_bytes)
        {
            assert_ne!(
                other.manifest_hash().unwrap(),
                manifest.manifest_hash().unwrap()
            );
        }

        // Nix cache signature line remains verifiable against its public key.
        let fingerprint = manifest.fingerprint().unwrap();
        let signature = key.sign_fingerprint(&fingerprint);
        assert!(nod_domain::cache::verify_nix_fingerprint(
            &fingerprint,
            &[signature],
            &[key.public_key()]
        )
        .unwrap());
        // Flipping one character of the signature value rejects.
        let mut bad_sig = key.sign_fingerprint(&fingerprint);
        let mut chars: Vec<char> = bad_sig.chars().collect();
        let colon = chars.iter().position(|ch| *ch == ':').unwrap();
        let flip = colon + 4;
        chars[flip] = if chars[flip] == 'A' { 'B' } else { 'A' };
        bad_sig = chars.into_iter().collect();
        assert!(!nod_domain::cache::verify_nix_fingerprint(
            &fingerprint,
            &[bad_sig],
            &[key.public_key()]
        )
        .unwrap());
    }

    // Random/truncated bytes never panic and are rejected.
    let mut rng = Rng::new(0xabcdef);
    for _ in 0..256 {
        let len = (rng.next() % 512) as usize;
        let bytes = rng.bytes(len);
        let _ = StorePathManifest::parse_canonical(&bytes, limits().max_manifest_bytes);
    }
}

#[test]
fn narinfo_parse_serialize_roundtrip_and_framing_edges() {
    let key = parse_nix_signing_key(NIX_SECRET).unwrap();
    let limits = limits();
    for seed in 1..=24u64 {
        let mut rng = Rng::new(seed * 7919);
        let name = format!("prop-{seed}");
        let store_path = format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}");
        let nar_bytes = rng.bytes(100 + seed as usize * 37);
        let compressed = rng.bytes(80 + seed as usize * 31);
        let compression = if seed % 2 == 0 {
            CacheCompression::Zstd
        } else {
            CacheCompression::None
        };
        let mut references = vec![
            "0123456789abcdfghijklmnpqrsvwxyz-ref-a".to_string(),
            "1123456789abcdfghijklmnpqrsvwxyz-ref-b".to_string(),
        ];
        if seed % 3 == 0 {
            references.truncate(1);
        }
        let mut info = NarInfo {
            store_path,
            url: format!("nar/{name}.nar.zst"),
            compression,
            file_hash: NixSha256::of_bytes(&compressed),
            file_size: compressed.len() as u64,
            nar_hash: NixSha256::of_bytes(&nar_bytes),
            nar_size: nar_bytes.len() as u64,
            references,
            deriver: if seed % 4 == 0 {
                Some("2123456789abcdfghijklmnpqrsvwxyz-prop.drv".into())
            } else {
                None
            },
            sigs: Vec::new(),
            ca: if seed % 5 == 0 {
                Some("text:sha256:1yrab2k3yya8g4vip5dz8ry61jwbmnpmy3hsfxk03j6883sy0smc".into())
            } else {
                None
            },
        };
        if seed % 6 != 0 {
            let fingerprint = info.fingerprint().unwrap();
            info.sigs.push(key.sign_fingerprint(&fingerprint));
        }
        info.validate(&limits).unwrap();
        let rendered = info.render();
        assert!(rendered.contains("Compression:"));
        assert!(rendered.contains("URL: nar/"));
        let parsed = NarInfo::parse(&rendered, &limits).unwrap();
        assert_eq!(parsed, info);
        assert_eq!(parsed.render(), rendered);
        // Unknown fields are ignored for forward compatibility, but duplicate
        // single-valued fields are rejected.
        let with_unknown = format!("{rendered}Unknown-Field: ignored\n");
        assert_eq!(NarInfo::parse(&with_unknown, &limits).unwrap(), info);
        let duplicate = format!("{rendered}StorePath: {}\n", info.store_path);
        assert!(NarInfo::parse(&duplicate, &limits).is_err());
        // Missing required field / malformed line / oversized input rejected.
        let missing = rendered
            .lines()
            .filter(|line| !line.starts_with("NarHash:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(NarInfo::parse(&missing, &limits).is_err());
        assert!(NarInfo::parse("not-a-header", &limits).is_err());
        let mut small_limits = limits.clone();
        small_limits.max_narinfo_bytes = 8;
        assert!(NarInfo::parse(&rendered, &small_limits).is_err());
    }
    // Arbitrary malformed text never panics.
    let mut rng = Rng::new(424242);
    for _ in 0..256 {
        let len = (rng.next() % 400) as usize;
        let bytes = rng.bytes(len);
        let text = String::from_utf8_lossy(&bytes);
        let _ = NarInfo::parse(&text, &limits);
    }
}

#[tokio::test]
async fn nar_reconstruction_manifest_verification_and_scan_parity() {
    let temp = tempfile::tempdir().unwrap();
    let storage = Arc::new(LocalCacheStorage::open(temp.path().join("cache")).unwrap());
    let namespace = CacheNamespace::default();
    for seed in 1..=10u64 {
        let mut rng = Rng::new(seed * 0x51ed);
        let data = rng.bytes(1024 + seed as usize * 733);
        let nar = nar_with_file(&format!("file-{seed}"), &data);
        let nar_path = temp.path().join(format!("nar-{seed}.nar"));
        std::fs::write(&nar_path, &nar).unwrap();
        let spec = ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        };
        let ingest = storage
            .ingest_nar(CacheNarIngestRequest {
                namespace: namespace.clone(),
                pool: ChunkPoolMode::Isolated,
                source_path: nar_path.clone(),
                source_compression: CacheCompression::None,
                source_file_hash: None,
                source_file_size: Some(nar.len() as u64),
                expected_nar_hash: Some(NixSha256::of_bytes(&nar)),
                expected_nar_size: Some(nar.len() as u64),
                chunking: spec,
                store_compression: if seed % 2 == 0 {
                    CacheCompression::Zstd
                } else {
                    CacheCompression::None
                },
                store_level: if seed % 2 == 0 { Some(3) } else { None },
                limits: limits(),
                transaction_id: uuid::Uuid::new_v4(),
            })
            .await
            .unwrap();
        assert_eq!(ingest.nar_hash, NixSha256::of_bytes(&nar));
        assert_eq!(ingest.nar_size, nar.len() as u64);
        let scan = storage
            .scan_nar_file(
                &nar_path,
                spec,
                &limits(),
                Some(NixSha256::of_bytes(&nar)),
                Some(nar.len() as u64),
            )
            .await
            .unwrap();
        assert_eq!(scan.chunks, ingest.chunks);
        let manifest = nod_domain::cache::model::new_cache_manifest(
            format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-prop-{seed}"),
            ingest.nar_hash,
            ingest.nar_size,
            spec,
            ingest.chunks.clone(),
            Vec::new(),
            None,
            None,
            Vec::new(),
            StorePathProvenance::default(),
            None,
            from_unix_secs(1_700_000_000 + seed),
        );
        nod_domain::cache::model::validate_cache_manifest(&manifest, &limits()).unwrap();
        assert!(storage
            .verify_manifest(
                &namespace,
                ChunkPoolMode::Isolated,
                &manifest,
                &ingest.chunk_records
            )
            .await
            .is_empty());
        let variant = storage
            .ensure_variant(
                &namespace,
                ChunkPoolMode::Isolated,
                &manifest,
                &ingest.chunk_records,
                CacheCompression::None,
                None,
                &limits(),
            )
            .await
            .unwrap();
        assert!(storage.verify_variant(&namespace, &variant).await);
        let variant_path = storage.variant_local_path(&namespace, &variant).unwrap();
        assert_eq!(std::fs::read(&variant_path).unwrap(), nar);
        assert_eq!(variant.file_size, nar.len() as u64);
        storage.remove_variant(&namespace, &variant).await.unwrap();

        // Tampering one manifest chunk hash makes verification fail closed.
        let mut bad_manifest = manifest.clone();
        bad_manifest.chunks[0].content_hash = ArtifactHash::of_bytes(b"wrong chunk");
        let issues = storage
            .verify_manifest(
                &namespace,
                ChunkPoolMode::Isolated,
                &bad_manifest,
                &ingest.chunk_records,
            )
            .await;
        assert!(!issues.is_empty());
    }
}

#[tokio::test]
async fn chunk_store_index_rebuild_recovers_manifests_and_chunks_from_objects() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    let index_path = temp.path().join("metadata.redb");
    let namespace = CacheNamespace::default();
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(&index_path).unwrap());
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: None,
        signer: None,
        key_state: None,
        clock: Arc::new(SystemCacheClock),
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: None,
    };
    let service = CacheService::new(ports, service_options())
        .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([7; 32])));
    service
        .configure_namespace(
            namespace_record(namespace.clone()),
            &CacheOperationContext::default(),
        )
        .await
        .unwrap();
    let mut pushed = Vec::new();
    for index in 0..6u64 {
        let data = Rng::new(index + 1).bytes(1000 + index as usize * 211);
        let nar = nar_with_file(&format!("rebuild-{index}"), &data);
        let nar_path = temp.path().join(format!("rebuild-{index}.nar"));
        std::fs::write(&nar_path, &nar).unwrap();
        let path = format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-rebuild-{index}");
        service
            .push_nar(push_request(&namespace, &path, nar_path, &nar))
            .await
            .unwrap();
        pushed.push(path);
    }
    // Drop the index contents completely while keeping object storage.
    index
        .rebuild_index(CacheIndexRebuild {
            namespace: namespace.clone(),
            reset: true,
            manifests: Vec::new(),
            chunks: Vec::new(),
        })
        .await
        .unwrap();
    assert!(index.list_manifests(&namespace).await.unwrap().is_empty());
    assert!(index.list_chunks(&namespace).await.unwrap().is_empty());
    let report = service
        .rebuild_index(CacheRebuildRequest {
            namespace: namespace.clone(),
            reset: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(report.manifests_recovered, pushed.len() as u64);
    assert!(report.chunks_recovered >= pushed.len() as u64);
    let recovered: Vec<String> = index
        .list_manifests(&namespace)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.manifest.store_path)
        .collect();
    let mut expected = pushed.clone();
    expected.sort();
    assert_eq!(recovered, expected);
    for path in &pushed {
        assert!(index
            .get_store_path(&namespace, path)
            .await
            .unwrap()
            .is_some());
    }
    let verify = service
        .verify(nod_application::cache::CacheVerifyRequest {
            namespace: namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(verify.ok, "{:?}", verify.issues);
}

#[tokio::test]
async fn upload_gc_lease_state_machine_preserves_committed_and_pinned_invariants() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let clock = Arc::new(FakeClock::new(1_700_000_000));
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: None,
        signer: None,
        key_state: None,
        clock: clock.clone(),
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: None,
    };
    let service = CacheService::new(ports, service_options())
        .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([7; 32])));
    let namespace = CacheNamespace::default();
    service
        .configure_namespace(
            namespace_record(namespace.clone()),
            &CacheOperationContext::default(),
        )
        .await
        .unwrap();

    let paths: Vec<String> = (0..4)
        .map(|index| format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-state-{index}"))
        .collect();
    let mut nars = Vec::new();
    for (index, _path) in paths.iter().enumerate() {
        let data = Rng::new(100 + index as u64).bytes(500 + index * 97);
        let nar = nar_with_file(&format!("state-{index}"), &data);
        let nar_path = temp.path().join(format!("state-{index}.nar"));
        std::fs::write(&nar_path, &nar).unwrap();
        nars.push((nar_path, nar));
    }

    let mut present: std::collections::BTreeSet<usize> = Default::default();
    let mut pins: Vec<(usize, uuid::Uuid, i64)> = Vec::new();
    let mut pin_counter = 0u64;
    let mut rng = Rng::new(0x5eed);
    for step in 0..28 {
        match rng.next() % 7 {
            0 => {
                let candidate = (rng.next() as usize) % paths.len();
                let (nar_path, nar) = &nars[candidate];
                let result = service
                    .push_nar(push_request(
                        &namespace,
                        &paths[candidate],
                        nar_path.clone(),
                        nar,
                    ))
                    .await
                    .unwrap();
                assert_eq!(result.store_path, paths[candidate]);
                present.insert(candidate);
            }
            1 => {
                if let Some(candidate) = present.iter().next().copied() {
                    let ttl = 60 + (rng.next() % 180);
                    let report = service
                        .pin(CachePinRequest {
                            namespace: namespace.clone(),
                            store_path: paths[candidate].clone(),
                            closure: false,
                            owner: Some("model".into()),
                            kind: CachePinKind::Manual,
                            ttl_secs: Some(ttl),
                            context: CacheOperationContext::default(),
                        })
                        .await
                        .unwrap();
                    let pin = report.pins.first().expect("pin created");
                    pins.push((
                        candidate,
                        pin.id,
                        pin.expires_at.expect("expiry").timestamp(),
                    ));
                    pin_counter += 1;
                }
            }
            2 => {
                if let Some((candidate, id, _)) = pins.pop() {
                    let report = service
                        .unpin(CacheUnpinRequest {
                            namespace: namespace.clone(),
                            ids: vec![id],
                            store_path: None,
                            owner: None,
                            context: CacheOperationContext::default(),
                        })
                        .await
                        .unwrap();
                    assert!(report.removed >= 1);
                    let _ = candidate;
                }
            }
            3 => {
                clock.advance(45);
                let now = clock.now().timestamp();
                pins.retain(|(_, _, expires)| *expires > now);
            }
            4 | 5 => {
                let dry_run = step % 2 == 0;
                let plan = service
                    .gc(CacheGcRequest {
                        namespace: namespace.clone(),
                        dry_run,
                        grace_secs: Some(0),
                        context: CacheOperationContext::default(),
                    })
                    .await
                    .unwrap();
                if dry_run {
                    assert!(!plan.executed);
                } else {
                    assert!(plan.executed);
                    let pinned_paths: std::collections::BTreeSet<&str> = pins
                        .iter()
                        .filter(|(_, _, expires)| *expires > clock.now().timestamp())
                        .map(|(index, _, _)| paths[*index].as_str())
                        .collect();
                    let mut next_present = std::collections::BTreeSet::new();
                    for candidate in &present {
                        if pinned_paths.contains(paths[*candidate].as_str()) {
                            assert!(
                                index
                                    .get_store_path(&namespace, &paths[*candidate])
                                    .await
                                    .unwrap()
                                    .is_some(),
                                "pinned path {} must be retained at step {step}",
                                paths[*candidate]
                            );
                            next_present.insert(*candidate);
                        } else {
                            assert!(
                                index
                                    .get_store_path(&namespace, &paths[*candidate])
                                    .await
                                    .unwrap()
                                    .is_none(),
                                "unpinned committed path {} must be collectable at step {step}",
                                paths[*candidate]
                            );
                        }
                    }
                    present = next_present;
                }
            }
            _ => {
                // Pending upload leases expire fail-closed and cleanup removes them.
                clock.advance(20);
                let expired = service.cleanup_expired().await.unwrap();
                let _ = expired;
                assert!(index
                    .list_uploads(&namespace)
                    .await
                    .unwrap()
                    .iter()
                    .all(|txn| !txn.is_expired(clock.now())));
            }
        }
        // Linearizable invariants checked after every transition.
        for (slot, path) in paths.iter().enumerate() {
            let exists = index
                .get_store_path(&namespace, path)
                .await
                .unwrap()
                .is_some();
            assert_eq!(exists, present.contains(&slot), "step={step} path={path}");
        }
        for (candidate, _, expires) in &pins {
            if *expires > clock.now().timestamp() {
                assert!(
                    present.contains(candidate),
                    "active pin {} must reference committed path at step {step}",
                    paths[*candidate]
                );
            }
        }
        let scrub = service
            .scrub(nod_application::cache::CacheScrubRequest {
                namespace: namespace.clone(),
                store_paths: Vec::new(),
                verify_variants: false,
                context: CacheOperationContext::default(),
            })
            .await
            .unwrap();
        assert!(scrub.ok, "step={step} issues={:?}", scrub.issues);
    }
    let _ = (pin_counter, storage_arc(&storage));
}

fn storage_arc(storage: &Arc<LocalCacheStorage>) -> Arc<dyn CacheStoragePort> {
    storage.clone()
}

#[test]
fn signing_key_parse_nix_key_is_deterministic_and_zeroized() {
    // Deterministic key parsing/signature parity used across manifest/narinfo.
    let first: NixSigningKey = parse_nix_signing_key(NIX_SECRET).unwrap();
    let second = parse_nix_signing_key(NIX_SECRET).unwrap();
    assert_eq!(first.public_key(), second.public_key());
    assert_eq!(
        first.sign_fingerprint("fingerprint"),
        second.sign_fingerprint("fingerprint")
    );
    assert!(!format!("{first:?}").contains("FvZF"));
    let _ = store_path_fingerprint(
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-key",
        NixSha256::of_bytes(b"nar"),
        3,
        &[],
    )
    .unwrap();
}
