//! Real-Nix integration tests for shared store-path infrastructure primitives.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use nod_application::store_path::{StoreDistributionOptions, StoreDistributionService};
use nod_domain::identity::NodeId;
use nod_domain::ports::store_path::{
    StorePathDistributionPort, StorePathGcLeasePort, StorePathNixPort,
};
use nod_domain::store_path::{
    path_hash_key, StoreClosureEntry, StorePathLimits, StorePathValidity, StoreStagingLimits,
};
use nod_infrastructure::store_path::nix::LocalStorePathNix;
use nod_infrastructure::store_path::runtime::{StorePathInfrastructure, StorePathRuntimeOptions};
use nod_infrastructure::store_path::staging::StagingClock;
use nod_infrastructure::store_path::validate_nar_bytes;

fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn run(command: &mut Command) -> String {
    let output = command.output().expect("nix command launches");
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct Fixture {
    _temp: tempfile::TempDir,
    source_store: PathBuf,
    target_store: PathBuf,
    base: String,
    root: String,
}

fn create_fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let source_store = temp.path().join("source-store");
    let target_store = temp.path().join("target-store");
    fs::create_dir_all(&source_store).unwrap();
    fs::create_dir_all(&target_store).unwrap();
    let base_file = temp.path().join("base.txt");
    fs::write(&base_file, b"shared store-path base content\n").unwrap();
    let base = run(Command::new("nix-store")
        .arg("--store")
        .arg(&source_store)
        .arg("--add")
        .arg(&base_file));
    let refs_file = temp.path().join("refs.json");
    fs::write(&refs_file, serde_json::to_vec(&vec![base.clone()]).unwrap()).unwrap();
    let root_file = temp.path().join("root.txt");
    fs::write(&root_file, b"shared store-path root content\n").unwrap();
    let root = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--references-list-json")
        .arg(&refs_file)
        .arg("--name")
        .arg("nod-store-path-root")
        .arg(&root_file));
    // Sign the root path with a real Nix key so signature preservation is
    // exercised end-to-end.
    let key_file = temp.path().join("nix-key");
    fs::write(
        &key_file,
        "test:+YOTfxfdqw/KxsZq47J7qwuJ+KPS9x+CcNQL7k+x478SF4jEcAtVQFOQh6LcmpsZqrSRbOlPuDl2a/suzbRkiQ==\n",
    )
    .unwrap();
    let status = Command::new("nix")
        .arg("store")
        .arg("sign")
        .arg("--store")
        .arg(&source_store)
        .arg("--key-file")
        .arg(&key_file)
        .arg(&root)
        .output()
        .expect("nix store sign launches");
    assert!(
        status.status.success(),
        "nix store sign failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    Fixture {
        _temp: temp,
        source_store,
        target_store,
        base,
        root,
    }
}

fn adapter(store: &Path, temp: &Path, name: &str) -> LocalStorePathNix {
    let base = temp.join(name);
    LocalStorePathNix::new(
        Some(store.to_path_buf()),
        base.join("leases"),
        base.join("roots"),
        base.join("tmp"),
    )
}

fn entry(path: &str) -> StoreClosureEntry {
    StoreClosureEntry {
        path: path.to_string(),
        references: Vec::new(),
        deriver: None,
        nar_hash: nod_domain::store_path::NixSha256::of_bytes(b"x"),
        nar_size: 1,
        sigs: Vec::new(),
        ca: None,
        content_addressed: false,
    }
}

#[tokio::test]
async fn metadata_export_import_preserve_nix_signatures_and_ca() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source = adapter(&fixture.source_store, temp.path(), "source");
    let target = adapter(&fixture.target_store, temp.path(), "target");
    let limits = StorePathLimits::default();

    let source_root = source.query_path_metadata(&fixture.root).await.unwrap();
    assert!(
        source_root.ca.is_some(),
        "fixture root should be content-addressed: {source_root:?}"
    );
    assert!(
        !source_root.signatures.is_empty(),
        "fixture root should carry a Nix signature"
    );
    assert_eq!(source_root.references, vec![fixture.base.clone()]);

    // Closure streaming returns sorted entries including both paths.
    let mut stream = source.query_closure(&fixture.root, &limits).await.unwrap();
    let mut entries = Vec::new();
    while let Some(batch) = stream.next_batch(1).await.unwrap() {
        entries.extend(batch);
    }
    stream.close().await.unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.windows(2).all(|pair| pair[0].path < pair[1].path));
    assert!(entries.iter().any(|item| item.path == fixture.root));
    assert!(entries.iter().any(|item| item.path == fixture.base));

    // Presence checks use store DB metadata, not NAR recomputation.
    let root_entry = entries
        .iter()
        .find(|item| item.path == fixture.root)
        .unwrap()
        .clone();
    assert_eq!(
        source
            .path_validity(&fixture.root, &root_entry)
            .await
            .unwrap(),
        StorePathValidity::Valid
    );
    let mut conflicting = root_entry.clone();
    conflicting.nar_hash = nod_domain::store_path::NixSha256::of_bytes(b"different");
    assert_eq!(
        source
            .path_validity(&fixture.root, &conflicting)
            .await
            .unwrap(),
        StorePathValidity::Conflict
    );
    let missing = entry("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing");
    assert_eq!(
        source.path_validity(&missing.path, &missing).await.unwrap(),
        StorePathValidity::Missing
    );

    // Export raw NARs and import into a clean target store in dependency order.
    let base_meta = source.query_path_metadata(&fixture.base).await.unwrap();
    let root_meta = source.query_path_metadata(&fixture.root).await.unwrap();
    let base_nar = temp.path().join("base.nar");
    let root_nar = temp.path().join("root.nar");
    let exported_base = source
        .export_nar(&fixture.base, &base_nar, &limits)
        .await
        .unwrap();
    assert_eq!(exported_base.nar_hash, base_meta.nar_hash);
    assert_eq!(exported_base.nar_size, base_meta.nar_size);
    let exported_root = source
        .export_nar(&fixture.root, &root_nar, &limits)
        .await
        .unwrap();
    assert_eq!(exported_root.nar_hash, root_meta.nar_hash);

    let imported_base = target
        .import_nar_metadata(&base_nar, &base_meta, &limits)
        .await
        .unwrap();
    assert!(!imported_base.already_present);
    let imported_root = target
        .import_nar_metadata(&root_nar, &root_meta, &limits)
        .await
        .unwrap();
    assert!(!imported_root.already_present);

    // Re-import is idempotent when local metadata matches.
    let reimport = target
        .import_nar_metadata(&root_nar, &root_meta, &limits)
        .await
        .unwrap();
    assert!(reimport.already_present);

    // Downstream trust/serving sees preserved Nix signatures and CA metadata.
    let local_root = target.query_path_metadata(&fixture.root).await.unwrap();
    assert_eq!(local_root.ca, root_meta.ca);
    assert_eq!(local_root.references, root_meta.references);
    assert_eq!(local_root.nar_hash, root_meta.nar_hash);
    assert_eq!(local_root.nar_size, root_meta.nar_size);
    for signature in &root_meta.signatures {
        assert!(local_root.signatures.contains(signature));
    }
    let local_base = target.query_path_metadata(&fixture.base).await.unwrap();
    assert_eq!(local_base.ca, base_meta.ca);

    target
        .verify_closure_complete(&fixture.root, &[fixture.base.clone(), fixture.root.clone()])
        .await
        .unwrap();
    assert!(target
        .verify_closure_complete(&fixture.root, std::slice::from_ref(&fixture.root))
        .await
        .is_err());

    // Importing a NAR whose bytes differ from metadata is rejected before
    // touching a clean target store.
    let clean_store = temp.path().join("clean-store");
    fs::create_dir_all(&clean_store).unwrap();
    let clean_target = adapter(&clean_store, temp.path(), "clean-target");
    let mut tampered = root_meta.clone();
    tampered.nar_hash = nod_domain::store_path::NixSha256::of_bytes(b"other");
    let err = clean_target
        .import_nar_metadata(&root_nar, &tampered, &limits)
        .await
        .unwrap_err();
    assert_eq!(
        err.code(),
        "store.invalid",
        "CA hash binding rejects tampered metadata before import"
    );
    let mut wrong_size = root_meta.clone();
    wrong_size.nar_size += 1;
    let err = clean_target
        .import_nar_metadata(&root_nar, &wrong_size, &limits)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.hash_mismatch");
    // A conflicting local path is never overwritten (use non-CA metadata so
    // the check reaches the local store conflict path).
    let mut conflicting = root_meta.clone();
    conflicting.nar_hash = nod_domain::store_path::NixSha256::of_bytes(b"other");
    conflicting.ca = None;
    let err = target
        .import_nar_metadata(&root_nar, &conflicting, &limits)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.path.conflict");
}

#[tokio::test]
async fn real_lix_ca_bindings_accept_valid_and_reject_forged_under_require_nix_signatures() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    // Verified against Lix 2.95.4; CppNix live verification remains
    // unavailable in this environment, so the pure Nix path derivation formula
    // is pinned by `store_path::ca` tests and here against real Lix metadata.
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("ca-store");
    fs::create_dir_all(&store).unwrap();
    let flat_file = temp.path().join("flat.txt");
    fs::write(&flat_file, b"flat content-addressed bytes").unwrap();
    let flat_path = run(Command::new("nix")
        .arg("store")
        .arg("add-file")
        .arg("--store")
        .arg(&store)
        .arg(&flat_file));
    let recursive_file = temp.path().join("recursive.txt");
    fs::write(&recursive_file, b"recursive content-addressed bytes").unwrap();
    let recursive_path = run(Command::new("nix-store")
        .arg("--store")
        .arg(&store)
        .arg("--add")
        .arg(&recursive_file));
    let nix = adapter(&store, temp.path(), "ca-nix");
    let limits = StorePathLimits::default();
    let flat_meta = nix.query_path_metadata(&flat_path).await.unwrap();
    let recursive_meta = nix.query_path_metadata(&recursive_path).await.unwrap();
    assert!(
        flat_meta
            .ca
            .as_deref()
            .is_some_and(|ca| ca.starts_with("fixed:sha256:")),
        "expected flat fixed CA metadata: {flat_meta:?}"
    );
    assert!(
        recursive_meta
            .ca
            .as_deref()
            .is_some_and(|ca| ca.starts_with("fixed:r:sha256:")),
        "expected recursive fixed CA metadata: {recursive_meta:?}"
    );
    let manifest_for = |metadata: &nod_domain::store_path::StorePathMetadata| {
        nod_domain::store_path::StorePathManifest::from_metadata(
            metadata,
            nod_domain::store_path::ChunkingSpec::default(),
            Vec::new(),
            Default::default(),
            keypair(7).node_id(),
            nod_domain::time::from_unix_secs(1_700_000_000),
        )
    };
    let recursive_manifest = manifest_for(&recursive_meta);
    let flat_manifest = manifest_for(&flat_meta);
    let policy = nod_domain::store_path::StoreTrustPolicy {
        require_nix_signatures: true,
        content_addressed_exempt: true,
        trusted_nix_keys: Vec::new(),
        ..Default::default()
    };
    // Valid fixed:r CA path accepted without Nix signatures.
    policy
        .verify_manifest_nix_signatures_with_content(&recursive_manifest, None)
        .unwrap();
    // Valid flat CA path requires the real raw content digest.
    assert_eq!(
        policy
            .verify_manifest_nix_signatures_with_content(&flat_manifest, None)
            .unwrap_err()
            .code(),
        "store.trust.nix"
    );
    let nar_path = temp.path().join("flat.nar");
    nix.export_nar(&flat_path, &nar_path, &limits)
        .await
        .unwrap();
    let content_digest = nix
        .flat_nar_content_digest(&nar_path, &limits)
        .await
        .unwrap()
        .expect("flat CA root is a regular file");
    let expected = nod_domain::store_path::ContentAddress::parse(flat_meta.ca.as_deref().unwrap())
        .unwrap()
        .digest;
    assert_eq!(content_digest, expected);
    policy
        .verify_manifest_nix_signatures_with_content(&flat_manifest, Some(content_digest))
        .unwrap();
    // Wrong content digest fails closed.
    assert_eq!(
        policy
            .verify_manifest_nix_signatures_with_content(
                &flat_manifest,
                Some(nod_domain::store_path::NixSha256::of_bytes(
                    b"wrong content"
                )),
            )
            .unwrap_err()
            .code(),
        "store.trust.nix"
    );
    // Forged CA digest/path binding fails closed even for a trusted node.
    let mut forged = recursive_meta.clone();
    let other_digest = nod_domain::store_path::NixSha256::of_bytes(b"forged nar");
    forged.ca = Some(format!("fixed:r:{}", other_digest.to_narinfo()));
    forged.nar_hash = other_digest;
    let forged_manifest = manifest_for(&forged);
    assert_eq!(
        policy
            .verify_manifest_nix_signatures_with_content(&forged_manifest, None)
            .unwrap_err()
            .code(),
        "store.trust.nix"
    );
    let mut malformed = recursive_meta.clone();
    malformed.ca = Some("fixed:r:sha256:abc".into());
    let malformed_manifest = manifest_for(&malformed);
    assert_eq!(
        policy
            .verify_manifest_nix_signatures_with_content(&malformed_manifest, None)
            .unwrap_err()
            .code(),
        "store.trust.nix"
    );

    // Cache trust policy applies the same CA binding (never exempts on the
    // presence of an unverified `ca` string).
    let cache_policy = nod_domain::cache::model::CacheTrustPolicy::default();
    cache_policy
        .verify_nix_signatures_with_revoked_and_content(
            &recursive_manifest,
            &std::collections::BTreeSet::new(),
            None,
        )
        .unwrap();
    assert!(cache_policy
        .verify_nix_signatures_with_revoked_and_content(
            &flat_manifest,
            &std::collections::BTreeSet::new(),
            None,
        )
        .is_err());
    cache_policy
        .verify_nix_signatures_with_revoked_and_content(
            &flat_manifest,
            &std::collections::BTreeSet::new(),
            Some(content_digest),
        )
        .unwrap();
    assert!(cache_policy
        .verify_nix_signatures_with_revoked_and_content(
            &forged_manifest,
            &std::collections::BTreeSet::new(),
            None,
        )
        .is_err());
}

fn keypair(seed: u8) -> nod_domain::identity::NodeKeypair {
    nod_domain::identity::NodeKeypair::from_secret_bytes([seed; 32])
}

#[tokio::test]
async fn gc_root_leases_and_persistent_roots_are_cleaned_and_scoped() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source = adapter(&fixture.source_store, temp.path(), "source");
    let gc = source.gc_roots();

    let missing_error = gc
        .register_export_lease("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing")
        .await
        .unwrap_err();
    assert_eq!(missing_error.code(), "store.not_found");

    let lease = gc.register_export_lease(&fixture.root).await.unwrap();
    assert_eq!(lease.entries.len(), 1);
    let link = PathBuf::from(&lease.entries[0].root_link);
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from(&fixture.root));
    gc.release_lease(&lease).await.unwrap();
    assert!(!link.exists());

    let import_lease = gc
        .register_import_lease(
            &[fixture.base.clone(), fixture.root.clone()],
            "campaign:step",
        )
        .await
        .unwrap();
    assert_eq!(import_lease.entries.len(), 2);
    for entry in &import_lease.entries {
        assert!(Path::new(&entry.root_link).is_symlink());
    }
    // Releasing with an escaping link path fails closed.
    let mut bad = import_lease.clone();
    bad.entries[0].root_link = "/tmp/escape.root".into();
    assert!(gc.release_lease(&bad).await.is_err());
    gc.release_lease(&import_lease).await.unwrap();

    let persistent = gc.register_persistent_root(&fixture.root).await.unwrap();
    assert!(fs::symlink_metadata(&persistent).is_ok());
    let expected_name = format!("{}.root", path_hash_key(&fixture.root).unwrap());
    assert!(persistent.ends_with(&expected_name));

    // Stale export lease cleanup removes temporary links but keeps roots.
    let stale = gc.register_export_lease(&fixture.root).await.unwrap();
    let removed = gc.cleanup_stale_leases().await.unwrap();
    assert!(removed >= 1);
    assert!(fs::symlink_metadata(&stale.entries[0].root_link).is_err());
    assert!(fs::symlink_metadata(&persistent).is_ok());
}

#[tokio::test]
async fn shared_nix_adapter_rejects_unknown_path_without_recomputing_hashes() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source = adapter(&fixture.source_store, temp.path(), "source");
    let missing = source
        .query_path_metadata("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing")
        .await
        .unwrap_err();
    assert_eq!(missing.code(), "store.not_found");
}

#[tokio::test]
async fn metadata_export_import_preserve_symlinks_executables_and_multi_references() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let source_store = temp.path().join("source-store");
    let target_store = temp.path().join("target-store");
    fs::create_dir_all(&source_store).unwrap();
    fs::create_dir_all(&target_store).unwrap();

    // Directory fixture with executable mode and a symlink inside the NAR.
    let tree = temp.path().join("tree");
    fs::create_dir_all(tree.join("bin")).unwrap();
    fs::write(tree.join("data.txt"), b"fixture data\n").unwrap();
    fs::write(tree.join("bin/tool"), b"#!/bin/sh\necho hi\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(tree.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("../data.txt", tree.join("bin/link")).unwrap();
    let tree_path = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--name")
        .arg("nod-symlink-exec-tree")
        .arg(&tree));
    assert!(tree_path.starts_with("/nix/store/"));

    let extra_file = temp.path().join("extra.txt");
    fs::write(&extra_file, b"extra reference fixture\n").unwrap();
    let extra = run(Command::new("nix-store")
        .arg("--store")
        .arg(&source_store)
        .arg("--add")
        .arg(&extra_file));

    let refs_file = temp.path().join("refs.json");
    fs::write(
        &refs_file,
        serde_json::to_vec(&vec![tree_path.clone(), extra.clone()]).unwrap(),
    )
    .unwrap();
    let root_file = temp.path().join("multi-root.txt");
    fs::write(&root_file, b"multi reference root\n").unwrap();
    let root = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--references-list-json")
        .arg(&refs_file)
        .arg("--name")
        .arg("nod-multi-ref-root")
        .arg(&root_file));

    let source = adapter(&source_store, temp.path(), "source");
    let target = adapter(&target_store, temp.path(), "target");
    let limits = StorePathLimits::default();
    let mut stream = source.query_closure(&root, &limits).await.unwrap();
    let mut entries = Vec::new();
    while let Some(batch) = stream.next_batch(2).await.unwrap() {
        entries.extend(batch);
    }
    stream.close().await.unwrap();
    assert_eq!(
        entries.len(),
        3,
        "multi-reference closure includes all paths"
    );
    let root_entry = entries
        .iter()
        .find(|item| item.path == root)
        .unwrap()
        .clone();
    assert_eq!(
        root_entry.references,
        vec![extra.clone(), tree_path.clone()]
    );
    let tree_entry = entries
        .iter()
        .find(|item| item.path == tree_path)
        .unwrap()
        .clone();

    // Export/import every path in dependency order and verify NAR metadata.
    for entry in [extra.clone(), tree_path.clone(), root.clone()] {
        let metadata = source.query_path_metadata(&entry).await.unwrap();
        let nar = temp
            .path()
            .join(format!("{}.nar", path_hash_key(&entry).unwrap()));
        let exported = source.export_nar(&entry, &nar, &limits).await.unwrap();
        assert_eq!(exported.nar_hash, metadata.nar_hash);
        let outcome = target
            .import_nar_metadata(&nar, &metadata, &limits)
            .await
            .unwrap();
        assert!(!outcome.already_present);
    }
    target
        .verify_closure_complete(&root, &[extra, tree_path.clone(), root.clone()])
        .await
        .unwrap();
    let imported_tree = target.query_path_metadata(&tree_path).await.unwrap();
    assert_eq!(imported_tree.nar_hash, tree_entry.nar_hash);
    assert_eq!(imported_tree.nar_size, tree_entry.nar_size);
    // Imported store path preserves executable mode and symlink structure.
    // Custom `--store <root>` stores materialize paths under `<root>/nix/store`.
    let target_tree = target_store.join(tree_path.trim_start_matches('/'));
    let bin_tool = target_tree.join("bin/tool");
    let bin_link = target_tree.join("bin/link");
    let mode = fs::metadata(&bin_tool).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode & 0o111, 0o111, "executable bits preserved: {mode:o}");
    assert!(fs::symlink_metadata(&bin_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::read_link(&bin_link).unwrap(),
        PathBuf::from("../data.txt")
    );
}

#[tokio::test]
async fn missing_closure_summary_is_not_found_not_gc_root_error() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    fs::create_dir_all(&store).unwrap();
    let clock: StagingClock = Arc::new(nod_domain::time::now);
    let infrastructure = StorePathInfrastructure::open_configured(
        &StorePathRuntimeOptions {
            store_dir: temp.path().join("shared/store"),
            nix_store_root: Some(store),
            temp_dir: None,
            staging_limits: StoreStagingLimits::default(),
            temp_ttl_secs: 3600,
            stale_lease_ttl_secs: 0,
        },
        clock,
    )
    .unwrap();
    let service = StoreDistributionService::new(
        infrastructure.ports(),
        StoreDistributionOptions::new(NodeId::parse_hex(&"a".repeat(64)).unwrap()),
    );
    let missing = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing";
    let error = service.closure_summary(missing).await.unwrap_err();
    assert_eq!(error.code(), "store.not_found");
    assert!(!error.to_string().contains("GC root"));
}

#[test]
fn real_nix_non_utf8_entry_and_symlink_target_nar_validates() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    let tree = temp.path().join("tree");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&tree).unwrap();
    let weird_name = std::ffi::OsStr::from_bytes(b"caf\xe9-\xff");
    fs::write(tree.join(weird_name), b"non-utf8 content").unwrap();
    let weird_target = std::ffi::OsStr::from_bytes(b"target-\xff");
    std::os::unix::fs::symlink(weird_target, tree.join("link")).unwrap();
    let path = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&store)
        .arg("--name")
        .arg("nod-nonutf8-tree")
        .arg(&tree));
    let dump = Command::new("nix")
        .arg("store")
        .arg("dump-path")
        .arg("--store")
        .arg(&store)
        .arg(&path)
        .env(
            "NIX_CONFIG",
            format!(
                "build-users-group =\nstore = local?root={}",
                store.display()
            ),
        )
        .output()
        .expect("nix store dump-path launches");
    assert!(
        dump.status.success(),
        "dump failed: {}",
        String::from_utf8_lossy(&dump.stderr)
    );
    validate_nar_bytes(&dump.stdout).unwrap();
}
