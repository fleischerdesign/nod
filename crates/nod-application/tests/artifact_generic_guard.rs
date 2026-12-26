//! Guard tests for slice 8: the generic artifact plane stays opaque and
//! contains no Nix closure export/import or vendor-specific code.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn read(root: &Path, relative: &str) -> String {
    std::fs::read_to_string(root.join(relative))
        .unwrap_or_else(|error| panic!("cannot read {relative}: {error}"))
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot read directory {}: {error}", dir.display()));
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|value| value.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn generic_artifact_code_has_no_nix_closure_or_export_import_tokens() {
    let root = workspace_root();
    const REMOVED_TOKENS: &[&str] = &[
        "nix_store_closure",
        "ArtifactNixMetadata",
        "ArtifactNixPath",
        "validate_nix_metadata",
        "ArtifactImportReport",
        "NixStorePort",
        "export_store_path",
        "import_closure",
        "verify_closure_export",
        "export_closure",
        "trusted_nix_public_keys",
        "require_nix_signatures",
        "max_closure_paths",
        "trusted_nix_keys",
        "serve_store_paths",
        "nix_store_root",
        "validate_nix_store_path",
        "parse_nix_public_key",
        "parse_nix_signature",
        "nix_base32_encode",
        "artifact_id_for_store_path",
    ];

    // Every file that makes up the generic opaque artifact plane.
    let generic_files = [
        "crates/nod-domain/src/artifact.rs",
        "crates/nod-application/src/artifacts.rs",
        "crates/nod-application/src/artifacts/tests.rs",
        "crates/nod-infrastructure/src/artifacts/cache.rs",
        "crates/nod-infrastructure/src/artifacts/http_cache.rs",
        "crates/nod-infrastructure/src/artifacts/iroh_blobs.rs",
        "crates/nod-infrastructure/src/artifacts/runtime.rs",
        "crates/nod-infrastructure/src/artifacts/mod.rs",
    ];
    for file in generic_files {
        let contents = read(&root, file);
        for token in REMOVED_TOKENS {
            assert!(
                !contents.contains(token),
                "{file} must not contain removed token `{token}`"
            );
        }
        // Production code (before any unit-test module) must not refer to
        // Nix or closures at all; only opaque generic bytes are handled.
        if !file.ends_with("/tests.rs") {
            let production = contents
                .split("#[cfg(test)]")
                .next()
                .unwrap_or(contents.as_str());
            let lower = production.to_ascii_lowercase();
            for word in lower.split(|character: char| !character.is_ascii_alphanumeric()) {
                assert!(
                    !matches!(word, "nix" | "nixos" | "closure" | "closures"),
                    "{file} production code must not mention `{word}`"
                );
            }
        }
    }

    // No other Rust source in the workspace may reference the removed
    // whole-closure artifact/Nix surface.
    let mut rust_files = Vec::new();
    collect_rust_files(&root.join("crates"), &mut rust_files);
    collect_rust_files(&root.join("src"), &mut rust_files);
    let guard_path = root.join("crates/nod-application/tests/artifact_generic_guard.rs");
    let repo_tokens = [
        "ArtifactKind::nix_store_closure",
        "nix_store_closure",
        "ArtifactNixMetadata",
        "ArtifactNixPath",
        "ArtifactImportReport",
        "NixStorePort",
        "export_store_path",
        "import_closure",
        "verify_closure_export",
        "validate_nix_metadata",
        "artifact_id_for_store_path",
    ];
    for path in rust_files {
        if path == guard_path {
            continue;
        }
        let contents = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        for token in repo_tokens {
            assert!(
                !contents.contains(token),
                "{} must not contain removed token `{token}`",
                path.display()
            );
        }
    }
}

#[test]
fn artifact_kind_and_manifest_are_generic_only() {
    use nod_domain::artifact::{
        manifest_from_chunks, ArtifactChunk, ArtifactHash, ArtifactKind, ArtifactTrustPolicy,
    };
    use nod_domain::identity::NodeKeypair;

    assert_eq!(ArtifactKind::generic().as_str(), "generic");
    assert_eq!(ArtifactKind::default(), ArtifactKind::generic());
    // Open kinds are accepted but never interpreted by the core.
    assert_eq!(
        ArtifactKind::parse("custom.artifact").unwrap().as_str(),
        "custom.artifact"
    );
    assert!(ArtifactKind::parse("bad kind").is_err());

    let key = NodeKeypair::from_secret_bytes([31; 32]);
    let mut manifest = manifest_from_chunks(
        "opaque-1",
        ArtifactKind::generic(),
        ArtifactHash::of_bytes(b"opaque"),
        6,
        vec![ArtifactChunk {
            index: 0,
            offset: 0,
            length: 6,
            hash: ArtifactHash::of_bytes(b"opaque"),
        }],
        key.node_id(),
    );
    manifest.sign(&key).unwrap();
    ArtifactTrustPolicy {
        trusted_nodes: vec![key.node_id()],
        require_manifest_signature: true,
    }
    .verify_manifest(&manifest)
    .unwrap();
    let canonical = String::from_utf8(manifest.canonical_bytes().unwrap()).unwrap();
    let lower = canonical.to_ascii_lowercase();
    for forbidden in ["nix", "closure", "store_path", "export", "import"] {
        assert!(
            !lower.contains(forbidden),
            "generic manifest bytes must not contain `{forbidden}`: {canonical}"
        );
    }
}

#[test]
fn obsolete_artifact_protocol_and_schema_files_are_gone() {
    let root = workspace_root();
    let protocol_schemas = root.join("docs/reference/schemas/protocol");
    for obsolete in [
        "artifact_manifest.schema.json",
        "artifact_chunk.schema.json",
        "artifact_pull.schema.json",
        "artifact_chunk_data.schema.json",
        "artifact_verify.schema.json",
        "artifact_verify_result.schema.json",
        "blob_serve.schema.json",
        "blob_serve_chunk.schema.json",
    ] {
        assert!(
            !protocol_schemas.join(obsolete).exists(),
            "obsolete protocol schema `{obsolete}` must be deleted"
        );
    }
    let messages = read(&root, "crates/nod-protocol/src/messages.rs");
    let schemas = read(&root, "crates/nod-protocol/src/schemas.rs");
    for obsolete in [
        "ArtifactPull",
        "ArtifactChunkData",
        "ArtifactVerify",
        "ArtifactVerifyResult",
        "BlobServe",
        "BlobServeChunk",
        "Message::ArtifactManifest",
        "Message::ArtifactPull",
    ] {
        assert!(
            !messages.contains(obsolete) && !schemas.contains(obsolete),
            "obsolete artifact wire type `{obsolete}` must be removed"
        );
    }
}
