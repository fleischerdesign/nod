//! Seeded parser, wire, NAR and staging failure-injection tests for the core
//! store-path distribution plane. Deterministic, local-only, bounded temp
//! directories cleaned up on drop.

use std::path::Path;

use base64::Engine as _;
use nod_domain::artifact::ArtifactHash;
use nod_domain::identity::NodeKeypair;
use nod_domain::store_path::path::NixSha256;
use nod_domain::store_path::{
    closure_digest, validate_nix_store_path, ChunkingSpec, ClosurePageValidator, NarChunk,
    StoreClosureEntry, StoreClosurePage, StoreClosurePageRequest, StorePathChunkRequest,
    StorePathLimits, StorePathManifest, StorePathManifestChunkPage, StorePathManifestHeader,
    StorePathMetadata, StorePathProvenance, StoreTrustPolicy,
};
use nod_domain::time::from_unix_secs;
use nod_infrastructure::store_path::staging::{
    StagingClock, StagingEngine, StagingEngineConfig, StagingError, StagingMode,
};
use nod_infrastructure::store_path::validate_nar_bytes;
use nod_protocol::codec::{decode_payload, decode_single_frame, encode_frame, encode_payload};
use nod_protocol::messages::{Message, StorePathChunkData as ProtocolChunkData};
use nod_protocol::ProtocolFailure;

fn key(seed: u8) -> NodeKeypair {
    NodeKeypair::from_secret_bytes([seed; 32])
}

fn store_path(name: &str) -> String {
    format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}")
}

fn seeded_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push((state >> 33) as u8);
    }
    out
}

fn entry(name: &str, refs: &[&str], content: &[u8]) -> StoreClosureEntry {
    let mut references: Vec<String> = refs.iter().map(|item| store_path(item)).collect();
    references.sort();
    references.dedup();
    StoreClosureEntry {
        path: store_path(name),
        references,
        deriver: None,
        nar_hash: NixSha256::of_bytes(content),
        nar_size: content.len() as u64,
        sigs: Vec::new(),
        ca: None,
        content_addressed: false,
    }
}

fn sample_page() -> StoreClosurePage {
    let entries = vec![entry("a", &[], b"a"), entry("root", &["a"], b"root")];
    let digest =
        closure_digest(&store_path("root"), &entries, &StorePathLimits::default()).unwrap();
    let mut page = StoreClosurePage {
        version: 1,
        request_id: "req-1".into(),
        root: store_path("root"),
        closure_digest: digest,
        page_index: 0,
        offset: 0,
        total_paths: entries.len() as u64,
        entries,
        next_offset: None,
        complete: true,
        serving_node_id: key(1).node_id(),
        signature: None,
    };
    page.sign(&key(1)).unwrap();
    page
}

fn sample_manifest() -> StorePathManifest {
    let entry = entry("root", &["a"], b"manifest bytes");
    let metadata = StorePathMetadata {
        store_path: entry.path.clone(),
        nar_hash: entry.nar_hash,
        nar_size: entry.nar_size,
        references: entry.references.clone(),
        deriver: None,
        ca: None,
        signatures: Vec::new(),
    };
    let chunks = vec![
        NarChunk {
            content_hash: ArtifactHash::of_bytes(b"manifest "),
            offset: 0,
            raw_len: 9,
        },
        NarChunk {
            content_hash: ArtifactHash::of_bytes(b"bytes"),
            offset: 9,
            raw_len: 5,
        },
    ];
    let mut manifest = StorePathManifest::from_metadata(
        &metadata,
        ChunkingSpec::default(),
        chunks,
        StorePathProvenance::default(),
        key(1).node_id(),
        from_unix_secs(1_700_000_000),
    );
    manifest.sign(&key(1)).unwrap();
    manifest
}

#[test]
fn seeded_closure_manifest_and_protocol_parsers_fail_closed() {
    let limits = StorePathLimits::default();
    let page = sample_page();
    let page_json = serde_json::to_vec(&page).unwrap();
    let manifest = sample_manifest();
    let manifest_json = manifest.canonical_bytes().unwrap();
    let trust = StoreTrustPolicy {
        trusted_nodes: vec![key(1).node_id()],
        require_nix_signatures: false,
        ..Default::default()
    };
    let mut validator = ClosurePageValidator::new(
        "req-1",
        &store_path("root"),
        Some(page.closure_digest),
        &limits,
    )
    .unwrap();
    validator.accept_page(&page).unwrap();
    assert_eq!(validator.finish().unwrap(), page.closure_digest);

    for seed in 0..64u64 {
        let noise = seeded_bytes(seed, 32);
        // Truncate canonical JSON at seeded boundaries: parsing must reject.
        let page_cut = (seed as usize * 7) % (page_json.len() + 1);
        assert!(serde_json::from_slice::<StoreClosurePage>(&page_json[..page_cut]).is_err());
        let manifest_cut = (seed as usize * 11) % (manifest_json.len() + 1);
        assert!(StorePathManifest::parse_canonical(
            &manifest_json[..manifest_cut],
            limits.max_manifest_bytes
        )
        .is_err());

        // Mutate one byte of canonical JSON: either parse fails or structural
        // and signature validation fails closed (never panics).
        for base in [&page_json, &manifest_json] {
            let mut mutated = base.clone();
            let index = (noise[0] as usize) % mutated.len();
            mutated[index] ^= noise[1].max(1);
            if base.as_ptr() == page_json.as_ptr() {
                if let Ok(parsed) = serde_json::from_slice::<StoreClosurePage>(&mutated) {
                    let valid = parsed.validate_structure(&limits).is_ok()
                        && trust.verify_page(key(1).node_id(), &parsed).is_ok();
                    assert!(!valid, "seed {seed}: mutated closure page accepted");
                }
            } else if let Ok(parsed) =
                StorePathManifest::parse_canonical(&mutated, limits.max_manifest_bytes)
            {
                let valid = parsed.validate(&limits).is_ok()
                    && parsed.verify_signature().is_ok()
                    && parsed.manifest_hash().is_ok();
                assert!(!valid, "seed {seed}: mutated manifest accepted");
            }
        }

        // Arbitrary seeded bytes must never panic any strict parser.
        let _ = serde_json::from_slice::<StoreClosurePage>(&noise);
        let _ = serde_json::from_slice::<StorePathManifest>(&noise);
        let _ = StorePathManifest::parse_canonical(&noise, limits.max_manifest_bytes);
        let _ = validate_nar_bytes(&noise);

        // Wire frames: every truncation is rejected typed; length overflow
        // is rejected before allocation.
        let message = Message::StoreClosurePage(page.clone());
        let frame = encode_frame(&message).unwrap();
        let cut = (seed as usize * 13) % (frame.len() + 1);
        assert!(decode_single_frame::<Message>(&frame[..cut]).is_err());
        let mut oversized = vec![0u8; 4];
        oversized.copy_from_slice(&(nod_protocol::codec::MAX_FRAME_BYTES as u32 + 1).to_be_bytes());
        assert!(matches!(
            decode_single_frame::<Message>(&oversized),
            Err(ProtocolFailure::FrameTooLarge { .. })
        ));
        let mut trailing = frame.clone();
        trailing.extend_from_slice(&noise[..1 + (seed as usize % 8)]);
        assert!(decode_single_frame::<Message>(&trailing).is_err());

        // Seeded malformed page request JSON with invalid limit/offset.
        let bad_request = format!(
            "{{\"request_id\":\"req-1\",\"root\":\"{}\",\"offset\":{},\"limit\":0,\"unknown\":true}}",
            store_path("root"),
            seed
        );
        assert!(decode_payload::<StoreClosurePageRequest>(bad_request.as_bytes()).is_err());
    }
}

#[test]
fn duplicate_overlapping_gap_chunks_pages_and_bounds_rejected() {
    let limits = StorePathLimits::default();
    let base = entry("a", &[], b"data");
    let root = entry("root", &["a"], b"root");
    let mut page = StoreClosurePage {
        version: 1,
        request_id: "req-1".into(),
        root: root.path.clone(),
        closure_digest: ArtifactHash::of_bytes(b"d"),
        page_index: 0,
        offset: 0,
        total_paths: 2,
        entries: vec![base.clone(), root],
        next_offset: Some(2),
        complete: false,
        serving_node_id: key(1).node_id(),
        signature: None,
    };
    page.sign(&key(1)).unwrap();
    page.validate_structure(&limits).unwrap();

    let mut duplicate = page.clone();
    duplicate.entries[1] = duplicate.entries[0].clone();
    duplicate.sign(&key(1)).unwrap();
    assert!(duplicate.validate_structure(&limits).is_err());

    let mut unsorted = page.clone();
    unsorted.entries.reverse();
    unsorted.sign(&key(1)).unwrap();
    assert!(unsorted.validate_structure(&limits).is_err());

    let mut gap = page.clone();
    gap.total_paths = 3;
    gap.offset = 1;
    gap.next_offset = Some(3);
    gap.validate_structure(&limits).unwrap();
    gap.next_offset = Some(4);
    assert!(gap.validate_structure(&limits).is_err());

    let mut complete_wrong = page.clone();
    complete_wrong.total_paths = 3;
    complete_wrong.complete = true;
    complete_wrong.next_offset = None;
    assert!(complete_wrong.validate_structure(&limits).is_err());
    complete_wrong.next_offset = Some(2);
    assert!(complete_wrong.validate_structure(&limits).is_err());

    let mut overflow = page.clone();
    overflow.offset = u64::MAX;
    overflow.total_paths = 2;
    assert!(overflow.validate_structure(&limits).is_err());

    let mut too_many = page.clone();
    too_many.total_paths = limits.max_closure_paths as u64 + 1;
    assert!(too_many.validate_structure(&limits).is_err());

    let mut traversal = page.clone();
    traversal.entries[0].path = "/nix/store/../../etc/passwd".into();
    traversal.sign(&key(1)).unwrap();
    assert!(traversal.validate_structure(&limits).is_err());

    let mut nul = page.clone();
    nul.root = format!("{}\0", store_path("root"));
    nul.sign(&key(1)).unwrap();
    assert!(nul.validate_structure(&limits).is_err());

    // Manifest chunk layout: duplicates, overlaps, gaps, wrong lengths and
    // bounds all fail closed.
    let manifest = sample_manifest();
    manifest.validate(&limits).unwrap();
    let mut gap = manifest.clone();
    gap.chunks[1].offset = 10;
    assert!(gap.validate(&limits).is_err());
    let mut overlap = manifest.clone();
    overlap.chunks[1].offset = 8;
    assert!(overlap.validate(&limits).is_err());
    let mut bad_chunking = manifest.clone();
    bad_chunking.chunks[0].raw_len = 10;
    bad_chunking.chunks[1].offset = 10;
    bad_chunking.chunks[1].raw_len = 4;
    bad_chunking.nar_size = 14;
    assert!(bad_chunking.validate(&limits).is_err());
    let mut zero_len = manifest.clone();
    zero_len.chunks[0].raw_len = 0;
    assert!(zero_len.validate(&limits).is_err());
    let over_max_chunk = manifest.clone();
    let mut tight = limits.clone();
    tight.max_chunk_bytes = 4;
    over_max_chunk.validate(&tight).unwrap_err();
    let too_many_chunks = manifest.clone();
    let mut tight_chunks = limits.clone();
    tight_chunks.max_chunks = 1;
    assert!(too_many_chunks.validate(&tight_chunks).is_err());
    let mut sum_mismatch = manifest.clone();
    sum_mismatch.nar_size += 1;
    assert!(sum_mismatch.validate(&limits).is_err());
    let mut zero_size = manifest.clone();
    zero_size.nar_size = 0;
    assert!(zero_size.validate(&limits).is_err());
    let mut secret_metadata = manifest.clone();
    secret_metadata
        .provenance
        .metadata
        .insert("private_key".into(), "x".into());
    assert!(secret_metadata.validate(&limits).is_err());
    let mut unknown_field = serde_json::to_value(&manifest).unwrap();
    unknown_field
        .as_object_mut()
        .unwrap()
        .insert("unexpected".into(), serde_json::json!(true));
    let bytes = serde_json::to_vec(&unknown_field).unwrap();
    assert!(StorePathManifest::parse_canonical(&bytes, limits.max_manifest_bytes).is_err());

    let mut chunk_dup_request = StorePathChunkRequest {
        request_id: "chunks-1".into(),
        scope: nod_domain::store_path::StorePathScope::Core,
        store_path: store_path("root"),
        manifest_hash: manifest.manifest_hash().unwrap(),
        chunks: vec![0, 0],
    };
    assert!(chunk_dup_request.validate(&limits).is_err());
    chunk_dup_request.chunks = vec![0, 1];
    chunk_dup_request.validate(&limits).unwrap();
    let mut too_many_requests = chunk_dup_request.clone();
    too_many_requests.chunks = (0..=limits.max_chunk_request_entries as u32).collect();
    assert!(too_many_requests.validate(&limits).is_err());

    // Manifest header/pages must match declared chunk counts and bindings.
    let header = StorePathManifestHeader {
        request_id: "manifest-1".into(),
        scope: nod_domain::store_path::StorePathScope::Core,
        version: manifest.version,
        store_path: manifest.store_path.clone(),
        nar_hash: manifest.nar_hash,
        nar_size: manifest.nar_size,
        chunking: manifest.chunking.clone(),
        references: manifest.references.clone(),
        deriver: manifest.deriver.clone(),
        ca: manifest.ca.clone(),
        sigs: manifest.sigs.clone(),
        provenance: manifest.provenance.clone(),
        serving_node_id: manifest.serving_node_id,
        created_at: manifest.created_at,
        manifest_hash: manifest.manifest_hash().unwrap(),
        signature: manifest.signature,
        chunk_count: manifest.chunks.len() as u64,
        tier: None,
    };
    header.validate(&limits).unwrap();
    let page = StorePathManifestChunkPage {
        request_id: header.request_id.clone(),
        scope: header.scope.clone(),
        store_path: header.store_path.clone(),
        manifest_hash: header.manifest_hash,
        page_index: 0,
        chunks: manifest.chunks.clone(),
        complete: true,
    };
    page.validate(&limits, &header).unwrap();
    let mut wrong_binding = page.clone();
    wrong_binding.manifest_hash = ArtifactHash::of_bytes(b"other");
    assert!(wrong_binding.validate(&limits, &header).is_err());
    let mut empty_nonfinal = page.clone();
    empty_nonfinal.chunks.clear();
    empty_nonfinal.complete = false;
    assert!(empty_nonfinal.validate(&limits, &header).is_err());

    // Request/source ticket bounds and syntax.
    assert!(
        validate_nix_store_path("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-name/child").is_err()
    );
    let bad_source = nod_domain::store_path::StoreClosurePageRequest {
        request_id: "req".into(),
        root: store_path("root"),
        closure_digest: None,
        offset: limits.max_closure_paths as u64 + 1,
        limit: Some(1),
    };
    assert!(bad_source.validate(&limits).is_err());
}

#[test]
fn nar_parser_rejects_seeded_truncated_traversal_nul_and_odd_inputs() {
    // Valid minimal NAR: nix-archive-1, opening, directory, closing.
    fn push_nar_token(out: &mut Vec<u8>, token: &str) {
        out.extend_from_slice(&(token.len() as u64).to_le_bytes());
        out.extend_from_slice(token.as_bytes());
        let pad = (8 - token.len() % 8) % 8;
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    let nar = {
        let mut out = Vec::new();
        for token in ["nix-archive-1", "(", "type", "directory", ")"] {
            push_nar_token(&mut out, token);
        }
        out
    };
    validate_nar_bytes(&nar).unwrap();

    // Every truncation point fails typed.
    for cut in 0..nar.len() {
        let error = validate_nar_bytes(&nar[..cut]).unwrap_err();
        assert!(
            matches!(
                error.code(),
                "store.invalid" | "store.path" | "store.limit" | "store.io" | "store.protocol"
            ),
            "unexpected NAR error code at cut {cut}: {}",
            error.code()
        );
    }

    // Traversal, NUL and trailing-padding inputs fail typed.
    let malformed_nar = |tokens: &[&[u8]]| {
        let mut out = Vec::new();
        for token in tokens {
            out.extend_from_slice(&(token.len() as u64).to_le_bytes());
            out.extend_from_slice(token);
            let pad = (8 - token.len() % 8) % 8;
            out.extend(std::iter::repeat_n(0u8, pad));
        }
        out
    };
    let traversal = malformed_nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"../escape",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"x",
        b")",
        b")",
        b")",
    ]);
    assert_eq!(
        validate_nar_bytes(&traversal).unwrap_err().code(),
        "store.path"
    );
    let nul_symlink = malformed_nar(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"symlink",
        b"target",
        b"a\0b",
        b")",
    ]);
    assert!(validate_nar_bytes(&nul_symlink).is_err());
    let mut trailing = nar.clone();
    trailing.push(1);
    assert!(validate_nar_bytes(&trailing).is_err());
    let mut odd_padding = nar.clone();
    let last = odd_padding.len() - 1;
    odd_padding[last] = 1;
    assert!(validate_nar_bytes(&odd_padding).is_err());

    // Seeded random inputs never panic and consume bounded memory.
    for seed in 0..128u64 {
        let bytes = seeded_bytes(seed, (seed as usize * 17) % 1024);
        let _ = validate_nar_bytes(&bytes);
    }
}

#[test]
fn protocol_chunk_wire_rejects_bad_base64_hash_length_and_bounds() {
    let bytes = b"valid chunk bytes";
    let hash = ArtifactHash::of_bytes(bytes);
    let valid = ProtocolChunkData {
        request_id: "chunks-1".into(),
        scope: nod_domain::store_path::StorePathScope::Core,
        store_path: store_path("root"),
        manifest_hash: ArtifactHash::of_bytes(b"manifest"),
        chunk_index: 0,
        content_hash: hash,
        raw_len: bytes.len() as u64,
        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    };
    valid.validate().unwrap();
    let encoded = encode_payload(&Message::StorePathChunkData(valid.clone())).unwrap();
    decode_payload::<Message>(&encoded).unwrap();

    let mut bad_base64 = valid.clone();
    bad_base64.data_base64 = "not base64!".into();
    assert!(bad_base64.validate().is_err());
    assert!(decode_payload::<Message>(
        serde_json::to_vec(&Message::StorePathChunkData(bad_base64))
            .unwrap()
            .as_slice()
    )
    .is_err());

    let mut wrong_length = valid.clone();
    wrong_length.raw_len += 1;
    assert!(wrong_length.validate().is_err());

    let mut wrong_hash = valid.clone();
    wrong_hash.content_hash = ArtifactHash::of_bytes(b"different");
    assert!(wrong_hash.validate().is_err());

    let mut zero_length = valid.clone();
    zero_length.raw_len = 0;
    assert!(zero_length.validate().is_err());

    let mut huge = valid.clone();
    let oversized = vec![0u8; (1024 * 1024) + 1];
    huge.data_base64
        .push_str(&base64::engine::general_purpose::STANDARD.encode(&oversized));
    assert!(huge.validate().is_err());

    let mut bad_path = valid;
    bad_path.store_path = "/nix/store/../../etc/passwd".into();
    assert!(bad_path.validate().is_err());
}

#[test]
fn staging_reservations_percent_quota_and_restart_are_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("stage");
    let clock: StagingClock = std::sync::Arc::new(|| from_unix_secs(100));
    let config = StagingEngineConfig {
        max_bytes: 12,
        max_disk_percent: Some(50),
        min_free_bytes: 0,
        ttl_secs: 60,
        temp_ttl_secs: 60,
        max_concurrent_transfers: 4,
        cleanup_interval_secs: 30,
    };
    let engine = StagingEngine::open(
        &root,
        config.clone(),
        clock.clone(),
        StagingMode::Persistent,
    )
    .unwrap();
    assert!(engine.effective_max_bytes() <= 12);
    assert_eq!(engine.effective_max_bytes(), 12);

    let a = b"aaaaaaaa".to_vec();
    let b = b"bbbbbbbb".to_vec();
    let ha = ArtifactHash::of_bytes(&a);
    let hb = ArtifactHash::of_bytes(&b);
    let lease_a = engine
        .acquire_operation("core", "op-1", &[(ha, a.len() as u64)])
        .unwrap();
    // Shared reservation for the same chunk succeeds and records one
    // reservation ref; a different chunk exceeding quota fails closed.
    let lease_a2 = engine
        .acquire_operation("core", "op-2", &[(ha, a.len() as u64)])
        .unwrap();
    let mut stats = engine.stats();
    assert_eq!(stats.reserved_bytes, a.len() as u64);
    assert_eq!(stats.used_bytes, 0);
    let too_large = engine
        .acquire_operation("core", "op-3", &[(hb, b.len() as u64)])
        .err()
        .unwrap();
    assert!(matches!(too_large, StagingError::Quota(_)));
    engine.put_chunk(&lease_a, &ha, &a, 1024).unwrap();
    engine.put_chunk(&lease_a2, &ha, &a, 1024).unwrap();
    stats = engine.stats();
    assert_eq!(stats.used_bytes, a.len() as u64);
    assert_eq!(stats.reserved_bytes, 0);
    // Shared chunk refcount: the first release keeps the chunk until the
    // second referencing lease releases it.
    engine.finish_success(&lease_a, &[ha]).unwrap();
    assert_eq!(engine.stats().used_bytes, a.len() as u64);
    engine.finish_success(&lease_a2, &[ha]).unwrap();
    assert_eq!(engine.stats().used_bytes, 0);

    // Crash restart keeps verified chunks, drops corrupt files and temp files.
    let lease = engine
        .acquire_operation("core", "op-crash", &[(ha, a.len() as u64)])
        .unwrap();
    engine.put_chunk(&lease, &ha, &a, 1024).unwrap();
    let chunk_path = engine.chunk_file("core", &ha);
    let corrupt = root.join("chunks/core/00").join("0".repeat(64));
    if let Some(parent) = corrupt.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&corrupt, b"corrupt").unwrap();
    let temp_file = root.join("tmp/orphan-pid65534-dead.tmp");
    std::fs::write(&temp_file, b"orphan").unwrap();
    drop(engine);
    let reopened = StagingEngine::open(&root, config, clock, StagingMode::Persistent).unwrap();
    assert!(!temp_file.exists());
    assert!(!corrupt.exists());
    assert!(chunk_path.exists());
    let resumed = reopened
        .acquire_operation("core", "op-resume", &[(ha, a.len() as u64)])
        .unwrap();
    assert_eq!(resumed.available_chunks, vec![ha]);
    assert_eq!(reopened.get_chunk("core", &ha, 1024).unwrap().unwrap(), a);
    reopened.finish_success(&resumed, &[ha]).unwrap();

    // Temp paths are confined; cleanup is non-destructive for live/active
    // temp files and only removes explicit/dead artifacts.
    let tmp = reopened.create_temp_path("import").unwrap();
    std::fs::write(&tmp, b"temp").unwrap();
    assert!(reopened.remove_temp_path(Path::new("/etc/passwd")).is_err());
    assert_eq!(reopened.cleanup_temp().unwrap(), 0);
    assert!(tmp.exists());
    reopened.remove_temp_path(&tmp).unwrap();
    assert!(!tmp.exists());
}
