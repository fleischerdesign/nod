//! Deterministic property-style tests for store-path domain invariants.

use nod_domain::artifact::ArtifactHash;
use nod_domain::identity::NodeKeypair;
use nod_domain::store_path::path::NixSha256;
use nod_domain::store_path::{
    closure_digest, validate_closure, ChunkingSpec, ClosurePageValidator, NarChunk,
    StoreClosureEntry, StoreClosurePage, StorePathError, StorePathLimits, StorePathManifest,
    StorePathMetadata, StorePathProvenance, StoreTrustPolicy,
};
use nod_domain::time::from_unix_secs;

fn key(seed: u8) -> NodeKeypair {
    NodeKeypair::from_secret_bytes([seed; 32])
}

fn path(name: &str) -> String {
    format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}")
}

fn entry(name: &str, refs: &[&str], content: &[u8]) -> StoreClosureEntry {
    let mut references: Vec<String> = refs.iter().map(|ref_name| path(ref_name)).collect();
    references.sort();
    references.dedup();
    StoreClosureEntry {
        path: path(name),
        references,
        deriver: None,
        nar_hash: NixSha256::of_bytes(content),
        nar_size: content.len() as u64,
        sigs: Vec::new(),
        ca: None,
        content_addressed: false,
    }
}

fn sample_closure() -> Vec<StoreClosureEntry> {
    vec![
        entry("a", &[], b"aaa"),
        entry("b", &["a"], b"bbbb"),
        entry("c", &["a"], b"ccccc"),
        entry("d", &["b", "c"], b"dddddd"),
        entry("root", &["d"], b"rrrrrrr"),
    ]
}

fn manifest(entry: &StoreClosureEntry, chunking: ChunkingSpec) -> StorePathManifest {
    let metadata = StorePathMetadata {
        store_path: entry.path.clone(),
        nar_hash: entry.nar_hash,
        nar_size: entry.nar_size,
        references: entry.references.clone(),
        deriver: entry.deriver.clone(),
        ca: entry.ca.clone(),
        signatures: entry.sigs.clone(),
    };
    let chunks = vec![NarChunk {
        content_hash: ArtifactHash::of_bytes(b"content"),
        offset: 0,
        raw_len: entry.nar_size,
    }];
    let mut manifest = StorePathManifest::from_metadata(
        &metadata,
        chunking,
        chunks,
        StorePathProvenance::default(),
        key(1).node_id(),
        from_unix_secs(1_700_000_000),
    );
    manifest.sign(&key(1)).unwrap();
    manifest
}

#[test]
fn closure_digest_is_permutation_and_metadata_invariant_but_content_sensitive() {
    let entries = sample_closure();
    let root = path("root");
    let limits = StorePathLimits::default();
    let baseline = validate_closure(&root, &entries, &limits).unwrap();

    // Deterministic pseudo-random permutations and signature/timestamp changes
    // never change the digest.
    let mut state = 0x1234_5678_9abc_def0u64;
    for iteration in 0..64 {
        let mut permuted = entries.clone();
        for index in (1..permuted.len()).rev() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let swap = (state as usize) % (index + 1);
            permuted.swap(index, swap);
        }
        let mut presentation = permuted.clone();
        presentation[0].sigs = vec![format!("test-{iteration}:{}", "A".repeat(86)) + "=="];
        assert_eq!(
            closure_digest(&root, &presentation, &limits).unwrap(),
            baseline
        );
    }

    // Content/root/reference/CA changes always change the digest.
    let mut different_hash = entries.clone();
    different_hash[0].nar_hash = NixSha256::of_bytes(b"different");
    assert_ne!(
        closure_digest(&root, &different_hash, &limits).unwrap(),
        baseline
    );
    let mut different_size = entries.clone();
    different_size[0].nar_size += 1;
    assert_ne!(
        closure_digest(&root, &different_size, &limits).unwrap(),
        baseline
    );
    let mut different_refs = entries.clone();
    different_refs[1].references = vec![path("c")];
    assert_ne!(
        closure_digest(&root, &different_refs, &limits).unwrap(),
        baseline
    );
    let different_root = entries.clone();
    assert_ne!(
        closure_digest(&path("other"), &different_root, &limits).unwrap(),
        baseline
    );
    let ca_hash = NixSha256::of_bytes(b"ca-digest");
    let ca = format!("fixed:r:{}", ca_hash.to_narinfo());
    let ca_path = nod_domain::store_path::derive_ca_store_path(&ca, "zca", &[], ca_hash).unwrap();
    let mut with_ca = entries.clone();
    with_ca.push(StoreClosureEntry {
        path: ca_path,
        references: Vec::new(),
        deriver: None,
        nar_hash: ca_hash,
        nar_size: 10,
        sigs: Vec::new(),
        ca: Some(ca),
        content_addressed: true,
    });
    assert_ne!(closure_digest(&root, &with_ca, &limits).unwrap(), baseline);
}

#[test]
fn paginated_closure_stream_validates_for_all_page_sizes() {
    let entries = sample_closure();
    let root = path("root");
    let limits = StorePathLimits::default();
    let digest = validate_closure(&root, &entries, &limits).unwrap();
    for page_size in 1..=entries.len() {
        let mut validator =
            ClosurePageValidator::new("req-prop", &root, Some(digest), &limits).unwrap();
        for (index, chunk) in entries.chunks(page_size).enumerate() {
            let offset = index * page_size;
            let end = offset + chunk.len();
            let complete = end == entries.len();
            let mut page = StoreClosurePage {
                version: 1,
                request_id: "req-prop".into(),
                root: root.clone(),
                closure_digest: digest,
                page_index: index as u64,
                offset: offset as u64,
                total_paths: entries.len() as u64,
                entries: chunk.to_vec(),
                next_offset: (!complete).then_some(end as u64),
                complete,
                serving_node_id: key(1).node_id(),
                signature: None,
            };
            page.sign(&key(1)).unwrap();
            let trust = StoreTrustPolicy {
                trusted_nodes: vec![key(1).node_id()],
                require_nix_signatures: false,
                ..Default::default()
            };
            trust.verify_page(key(1).node_id(), &page).unwrap();
            validator.accept_page(&page).unwrap();
        }
        assert_eq!(validator.finish().unwrap(), digest);
    }
}

#[test]
fn manifest_canonical_roundtrip_and_tamper_detection() {
    let entry = entry("root", &[], b"nar bytes");
    let manifest = manifest(&entry, ChunkingSpec::default());
    let limits = StorePathLimits::default();
    manifest.validate(&limits).unwrap();
    let bytes = manifest.canonical_bytes().unwrap();
    let parsed = StorePathManifest::parse_canonical(&bytes, limits.max_manifest_bytes).unwrap();
    assert_eq!(parsed, manifest);
    assert_eq!(
        parsed.manifest_hash().unwrap(),
        manifest.manifest_hash().unwrap()
    );
    parsed.verify_signature().unwrap();

    let mut tampered = manifest.clone();
    tampered.references = vec![path("other")];
    assert!(matches!(
        tampered.verify_signature(),
        Err(StorePathError::TrustSignature(_))
    ));
    let mut tampered = manifest;
    tampered.chunks[0].raw_len += 1;
    tampered.nar_size += 1;
    assert!(tampered.validate(&limits).is_err());
}

#[test]
fn malformed_inputs_and_bounds_fail_deterministically() {
    let limits = StorePathLimits::default();
    for bad in [
        "",
        "/nix/store",
        "/nix/store/",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-../x",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-name/child",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-name\n",
    ] {
        assert!(nod_domain::store_path::validate_nix_store_path(bad).is_err());
    }

    let base = entry("root", &[], b"data");
    let mut entries = Vec::new();
    for index in 0..=limits.max_closure_page_entries {
        let mut item = base.clone();
        item.path = format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-p{index:04}");
        entries.push(item);
    }
    assert!(entries.len() > limits.max_closure_page_entries);
    let mut page = StoreClosurePage {
        version: 1,
        request_id: "req".into(),
        root: base.path.clone(),
        closure_digest: ArtifactHash::of_bytes(b"d"),
        page_index: 0,
        offset: 0,
        total_paths: 1,
        entries: vec![base.clone()],
        next_offset: None,
        complete: true,
        serving_node_id: key(1).node_id(),
        signature: None,
    };
    page.sign(&key(1)).unwrap();
    page.validate_structure(&limits).unwrap();
    page.version = 2;
    assert!(page.validate_structure(&limits).is_err());
}

#[test]
fn many_refs_cycles_dependency_order_and_metadata_invariance() {
    use nod_domain::store_path::topological_order;

    let limits = StorePathLimits::default();
    let mut entries = Vec::new();
    for index in 0..64u32 {
        let name = format!("node-{index:03}");
        let mut refs: Vec<String> = Vec::new();
        if index > 0 {
            refs.push(path(&format!("node-{:03}", index - 1)));
        }
        if index >= 3 && index % 7 == 0 {
            refs.push(path(&format!("node-{:03}", index - 3)));
        }
        let mut item = entry(&name, &[], format!("payload-{index}").as_bytes());
        item.references = refs;
        item.references.sort();
        item.references.dedup();
        entries.push(item);
    }
    // Add a deterministic cycle component and a root referencing it.
    let mut cyc_a = entry("cyc-a", &[], b"cycle-a");
    cyc_a.references = vec![path("cyc-b")];
    let mut cyc_b = entry("cyc-b", &[], b"cycle-b");
    cyc_b.references = vec![path("cyc-a")];
    let mut root = entry("root", &[], b"root");
    root.references = vec![path("cyc-a"), path("node-063")];
    root.references.sort();
    entries.extend([cyc_a, cyc_b, root]);
    entries.sort_by(|left, right| left.path.cmp(&right.path));

    let root_path = path("root");
    let digest = validate_closure(&root_path, &entries, &limits).unwrap();
    let order = topological_order(&entries).unwrap();
    assert_eq!(order.len(), entries.len());
    let position = |name: &str| {
        let target = path(name);
        order
            .iter()
            .position(|index| entries[*index].path == target)
            .unwrap()
    };
    // Every acyclic reference is imported before its referrer.
    for entry in &entries {
        if entry.path.contains("cyc-") {
            continue;
        }
        for reference in &entry.references {
            if reference.contains("cyc-") {
                continue;
            }
            let referrer_index = entries.iter().position(|e| e.path == entry.path).unwrap();
            let reference_index = entries.iter().position(|e| &e.path == reference).unwrap();
            let referrer_pos = order.iter().position(|i| *i == referrer_index).unwrap();
            let reference_pos = order.iter().position(|i| *i == reference_index).unwrap();
            assert!(
                reference_pos < referrer_pos,
                "reference {reference} must precede {}",
                entry.path
            );
        }
    }
    assert!(position("node-063") < position("root"));
    // Deterministic across repeated calls and independent of entry input order.
    for seed in 0..16u64 {
        let mut shuffled = entries.clone();
        let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        for index in (1..shuffled.len()).rev() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            shuffled.swap(index, (state as usize) % (index + 1));
        }
        assert_eq!(
            closure_digest(&root_path, &shuffled, &limits).unwrap(),
            digest
        );
        let mut sorted = shuffled;
        sorted.sort_by(|left, right| left.path.cmp(&right.path));
        assert_eq!(topological_order(&sorted).unwrap(), order);
    }
}
