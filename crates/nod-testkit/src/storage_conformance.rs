//! Shared storage-backend conformance suite.
//!
//! Runs the same content-addressed object, chunk/manifest, temp-file, NAR
//! ingest, variant (including multipart-sized object) and integrity checks
//! against local filesystem and S3-compatible backends.

use std::path::Path;
use std::sync::Arc;

use nod_domain::artifact::ArtifactHash;
use nod_domain::cache::model::*;
use nod_domain::cache::nix::NixSha256;
use nod_domain::ports::cache::{CacheDataPort, CacheNarIngestRequest, CacheStoragePort};
use nod_domain::time::from_unix_secs;

fn token(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
    let padding = (8 - (bytes.len() % 8)) % 8;
    out.extend(std::iter::repeat_n(0u8, padding));
    out
}

/// Builds a minimal valid NAR containing one regular file.
pub fn nar_with_file(name: &str, data: &[u8]) -> Vec<u8> {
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

/// Runs the full storage conformance suite against the supplied ports.
#[allow(clippy::too_many_arguments)]
pub async fn run_storage_conformance(
    storage: Arc<dyn CacheStoragePort>,
    data: Arc<dyn CacheDataPort>,
    temp_dir: &Path,
    namespace: CacheNamespace,
    pool: ChunkPoolMode,
    chunking: ChunkingSpec,
    limits: CacheLimits,
) {
    std::fs::create_dir_all(temp_dir).expect("create conformance temp dir");

    // ---- Encoded chunk object put/get/has/remove and validation ----
    let chunk_bytes = pseudo_random_bytes(4096, 17);
    let encoded_hash = ArtifactHash::of_bytes(&chunk_bytes);
    let encoding = ChunkEncoding {
        codec: CacheCompression::None,
        level: None,
        encoded_hash,
        raw_len: chunk_bytes.len() as u64,
        encoded_len: chunk_bytes.len() as u64,
    };
    assert!(
        storage
            .put_encoded_chunk(&namespace, pool, &encoding, &chunk_bytes)
            .await
            .expect("put encoded chunk"),
        "first chunk write must create the object"
    );
    assert!(
        !storage
            .put_encoded_chunk(&namespace, pool, &encoding, &chunk_bytes)
            .await
            .expect("idempotent chunk write"),
        "duplicate chunk write must be idempotent"
    );
    assert!(storage
        .has_encoded_chunk(&namespace, pool, &encoding)
        .await
        .expect("has chunk"));
    let got = storage
        .get_encoded_chunk(&namespace, pool, &encoding, chunk_bytes.len() as u64)
        .await
        .expect("get chunk");
    assert_eq!(got, chunk_bytes);
    assert!(
        storage
            .get_encoded_chunk(&namespace, pool, &encoding, 16)
            .await
            .is_err(),
        "chunk read must honor max_bytes"
    );
    let mut corrupted = chunk_bytes.clone();
    corrupted[0] ^= 0xff;
    let bad_encoding = ChunkEncoding {
        encoded_hash: ArtifactHash::of_bytes(&chunk_bytes),
        ..encoding.clone()
    };
    assert!(
        storage
            .put_encoded_chunk(&namespace, pool, &bad_encoding, &corrupted)
            .await
            .is_err(),
        "hash mismatch must reject chunk write"
    );
    assert!(storage
        .remove_encoded_chunk(&namespace, pool, &encoding)
        .await
        .expect("remove chunk"));
    assert!(!storage
        .remove_encoded_chunk(&namespace, pool, &encoding)
        .await
        .expect("remove missing chunk"));
    assert!(!storage
        .has_encoded_chunk(&namespace, pool, &encoding)
        .await
        .expect("missing chunk"));

    // ---- Manifest object put/get/list/verify/remove ----
    let manifest_bytes = br#"{"conformance":"manifest"}"#.to_vec();
    let manifest_hash = ArtifactHash::of_bytes(&manifest_bytes);
    storage
        .put_manifest_object(&namespace, &manifest_hash, &manifest_bytes)
        .await
        .expect("put manifest object");
    assert_eq!(
        storage
            .get_manifest_object(&namespace, &manifest_hash, 1024)
            .await
            .expect("get manifest object"),
        manifest_bytes
    );
    assert!(
        storage
            .get_manifest_object(&namespace, &manifest_hash, 4)
            .await
            .is_err(),
        "manifest read must honor max_bytes"
    );
    assert!(
        storage
            .put_manifest_object(
                &namespace,
                &ArtifactHash::of_bytes(b"different"),
                &manifest_bytes
            )
            .await
            .is_err(),
        "manifest hash mismatch must be rejected"
    );
    assert!(storage
        .list_manifest_objects(&namespace)
        .await
        .expect("list manifest objects")
        .contains(&manifest_hash));
    assert!(storage
        .remove_manifest_object(&namespace, &manifest_hash)
        .await
        .expect("remove manifest object"));
    assert!(!storage
        .remove_manifest_object(&namespace, &manifest_hash)
        .await
        .expect("remove missing manifest object"));

    // ---- Temp file range read/write + cleanup ----
    let temp = storage
        .create_temp_file("conformance")
        .await
        .expect("create temp file");
    storage
        .write_temp_range(&temp, 4, b"world")
        .await
        .expect("write temp range");
    let range = storage
        .read_temp_range(&temp, 4, 5)
        .await
        .expect("read temp range");
    assert_eq!(range, b"world");
    storage
        .remove_temp_file(&temp)
        .await
        .expect("remove temp file");
    storage.cleanup_tmp().await.expect("cleanup tmp");

    // ---- NAR ingest, chunk verification, scan, variant generation ----
    let small_data = b"conformance cache payload ".repeat(512);
    let nar = nar_with_file("data.txt", &small_data);
    let nar_path = temp_dir.join("small.nar");
    std::fs::write(&nar_path, &nar).expect("write small NAR");
    let ingest = data
        .ingest_nar(CacheNarIngestRequest {
            namespace: namespace.clone(),
            pool,
            source_path: nar_path.clone(),
            source_compression: CacheCompression::None,
            source_file_hash: None,
            source_file_size: Some(nar.len() as u64),
            expected_nar_hash: Some(NixSha256::of_bytes(&nar)),
            expected_nar_size: Some(nar.len() as u64),
            chunking,
            store_compression: CacheCompression::Zstd,
            store_level: Some(3),
            limits: limits.clone(),
            transaction_id: uuid::Uuid::new_v4(),
        })
        .await
        .expect("ingest small NAR");
    assert_eq!(ingest.nar_hash, NixSha256::of_bytes(&nar));
    assert!(!ingest.chunk_records.is_empty());
    assert_eq!(ingest.chunks_total as usize, ingest.chunks.len());
    for record in &ingest.chunk_records {
        for encoding in &record.encodings {
            data.verify_chunk(&namespace, pool, record, encoding)
                .await
                .expect("stored chunk verifies");
        }
        let raw = data
            .read_chunk_raw(&namespace, pool, record)
            .await
            .expect("read stored chunk");
        assert_eq!(ArtifactHash::of_bytes(&raw), record.content_hash);
        assert_eq!(raw.len() as u64, record.raw_len);
    }
    let scanned = storage
        .scan_chunks(&namespace, pool, &limits)
        .await
        .expect("scan stored chunks");
    for record in &ingest.chunk_records {
        assert!(
            scanned
                .iter()
                .any(|entry| entry.content_hash == record.content_hash),
            "scan_chunks must recover ingested chunk {}",
            record.content_hash
        );
    }
    let manifest = nod_domain::cache::model::new_cache_manifest(
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-conformance".into(),
        ingest.nar_hash,
        ingest.nar_size,
        chunking,
        ingest.chunks.clone(),
        Vec::new(),
        None,
        None,
        Vec::new(),
        StorePathProvenance::default(),
        None,
        from_unix_secs(1_700_000_000),
    );
    nod_domain::cache::model::validate_cache_manifest(&manifest, &limits)
        .expect("manifest validates");
    let manifest_bytes = manifest.canonical_bytes().expect("canonical manifest");
    let manifest_hash = ArtifactHash::of_bytes(&manifest_bytes);
    storage
        .put_manifest_object(&namespace, &manifest_hash, &manifest_bytes)
        .await
        .expect("put canonical manifest");
    assert!(storage
        .list_manifest_objects(&namespace)
        .await
        .expect("list canonical manifests")
        .contains(&manifest_hash));
    assert!(
        data.verify_manifest(&namespace, pool, &manifest, &ingest.chunk_records)
            .await
            .is_empty(),
        "manifest verification must be clean"
    );
    for compression in [CacheCompression::None, CacheCompression::Zstd] {
        let variant = data
            .ensure_variant(
                &namespace,
                pool,
                &manifest,
                &ingest.chunk_records,
                compression,
                if compression == CacheCompression::Zstd {
                    Some(3)
                } else {
                    None
                },
                &limits,
            )
            .await
            .expect("ensure variant");
        assert!(data.verify_variant(&namespace, &variant).await);
        assert_eq!(
            storage
                .variant_size(&namespace, &variant)
                .await
                .expect("variant size"),
            Some(variant.file_size)
        );
        let offset = (variant.file_size / 3).min(variant.file_size.saturating_sub(1));
        let len = (variant.file_size - offset).min(257);
        let ranged = storage
            .read_variant_range(&namespace, &variant, offset, len)
            .await
            .expect("read variant range");
        assert_eq!(ranged.len() as u64, len);
        if let Some(path) = storage.variant_local_path(&namespace, &variant) {
            let full = std::fs::read(path).expect("read local variant");
            assert_eq!(ranged, full[offset as usize..(offset + len) as usize]);
        }
        assert!(data
            .remove_variant(&namespace, &variant)
            .await
            .expect("remove variant"));
        assert!(!data.verify_variant(&namespace, &variant).await);
    }

    // ---- Large NAR variant exercises multipart (S3) / file copy (local) ----
    let large_data = pseudo_random_bytes(6 * 1024 * 1024, 991);
    let large_nar = nar_with_file("large.bin", &large_data);
    let large_path = temp_dir.join("large.nar");
    std::fs::write(&large_path, &large_nar).expect("write large NAR");
    let large_chunking = ChunkingSpec {
        min: 64 * 1024,
        avg: 256 * 1024,
        max: 512 * 1024,
    };
    let mut large_limits = limits.clone();
    large_limits.max_nar_bytes = 16 * 1024 * 1024;
    large_limits.max_chunks = 4096;
    large_limits.max_chunk_bytes = 1024 * 1024;
    let large_ingest = data
        .ingest_nar(CacheNarIngestRequest {
            namespace: namespace.clone(),
            pool,
            source_path: large_path,
            source_compression: CacheCompression::None,
            source_file_hash: None,
            source_file_size: Some(large_nar.len() as u64),
            expected_nar_hash: Some(NixSha256::of_bytes(&large_nar)),
            expected_nar_size: Some(large_nar.len() as u64),
            chunking: large_chunking,
            store_compression: CacheCompression::None,
            store_level: None,
            limits: large_limits.clone(),
            transaction_id: uuid::Uuid::new_v4(),
        })
        .await
        .expect("ingest large NAR");
    let large_manifest = nod_domain::cache::model::new_cache_manifest(
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-conformance-large".into(),
        large_ingest.nar_hash,
        large_ingest.nar_size,
        large_chunking,
        large_ingest.chunks.clone(),
        Vec::new(),
        None,
        None,
        Vec::new(),
        StorePathProvenance::default(),
        None,
        from_unix_secs(1_700_000_001),
    );
    nod_domain::cache::model::validate_cache_manifest(&large_manifest, &large_limits)
        .expect("large manifest validates");
    let large_variant = data
        .ensure_variant(
            &namespace,
            pool,
            &large_manifest,
            &large_ingest.chunk_records,
            CacheCompression::None,
            None,
            &large_limits,
        )
        .await
        .expect("ensure large variant (multipart on S3)");
    assert_eq!(large_variant.file_size, large_nar.len() as u64);
    assert!(data.verify_variant(&namespace, &large_variant).await);
    let tail = storage
        .read_variant_range(&namespace, &large_variant, large_variant.file_size - 17, 17)
        .await
        .expect("read large variant tail");
    assert_eq!(tail, large_nar[large_nar.len() - 17..]);
    data.remove_variant(&namespace, &large_variant)
        .await
        .expect("remove large variant");

    storage.cleanup_tmp().await.expect("final tmp cleanup");
}
