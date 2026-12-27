//! Cache Nix export adapter delegating to the shared store-path Nix adapter.
//!
//! Preserves the existing `CacheNixExportPort` API/error codes while reusing
//! shared metadata spooling/parsing, raw-NAR export/import (metadata
//! preserving), GC-root leases and disk preflight.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use uuid::Uuid;

use nod_domain::artifact::{ensure_disk_space, required_import_space, ArtifactError, ArtifactHash};
use nod_domain::cache::model::{
    CacheLimits, CacheTrustPolicy, StorePathManifest, StorePathMetadata,
};
use nod_domain::cache::peer::{CacheGcRootLease, CacheImportOutcome};
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheNixExportPort;
use nod_domain::ports::store_path::{StorePathGcLeasePort as _, StorePathNixPort as _};
use nod_domain::store_path::{
    StorePathError, StorePathGcLease, StorePathLeaseKind, StorePathMetadata as SharedMetadata,
};
use nod_domain::time::now;

use crate::cache::validate_nix_store_path;
use crate::store_path::nix::LocalStorePathNix;

/// Nix CLI NAR export adapter.
#[derive(Debug, Clone)]
pub struct LocalCacheNixExport {
    shared: LocalStorePathNix,
    gc_roots_dir: PathBuf,
}

fn map_error(error: StorePathError) -> NodError {
    match error {
        StorePathError::Limit(_) => NodError::artifact("artifact.limit", error.detail()),
        StorePathError::HashMismatch { .. } => {
            NodError::artifact("artifact.hash_mismatch", error.detail())
        }
        StorePathError::Path(_) => NodError::artifact("artifact.invalid", error.detail()),
        StorePathError::PathConflict(_) => NodError::artifact("cache.conflict", error.detail()),
        StorePathError::Io(_) => NodError::artifact("cache.io", error.detail()),
        StorePathError::GcRoot(_) => NodError::artifact("cache.gc_root", error.detail()),
        StorePathError::Import(_) => NodError::artifact("cache.import", error.detail()),
        StorePathError::NotFound(_) | StorePathError::Closure(_) => {
            NodError::artifact("cache.nix", error.detail())
        }
        StorePathError::Invalid(_) => NodError::artifact("artifact.invalid", error.detail()),
        StorePathError::ManifestMismatch(_) | StorePathError::ManifestStale(_) => {
            NodError::artifact("cache.manifest_invalid", error.detail())
        }
        StorePathError::TrustSignature(_) | StorePathError::TrustNode(_) => {
            NodError::artifact("cache.trust", error.detail())
        }
        StorePathError::TrustNix(_) | StorePathError::TrustNixRevoked(_) => {
            NodError::artifact("cache.trust.nix", error.detail())
        }
        StorePathError::ClosureMismatch(_) | StorePathError::ClosureStale(_) => {
            NodError::artifact("cache.closure", error.detail())
        }
        other => NodError::artifact("cache.nix", other.detail()),
    }
}

impl LocalCacheNixExport {
    /// Creates an adapter for the system store or a custom `--store` root.
    pub fn new(
        store_root: Option<PathBuf>,
        gc_roots_dir: impl Into<PathBuf>,
        lease_roots_dir: impl Into<PathBuf>,
    ) -> Self {
        let gc_roots_dir = gc_roots_dir.into();
        let lease_roots_dir = lease_roots_dir.into();
        let temp_dir = lease_roots_dir
            .parent()
            .unwrap_or_else(|| Path::new("/tmp"))
            .join("nix-export-tmp");
        let shared =
            LocalStorePathNix::new(store_root, lease_roots_dir, gc_roots_dir.clone(), temp_dir)
                .with_stale_lease_ttl_secs(0);
        Self {
            shared,
            gc_roots_dir,
        }
    }

    /// Overrides the Nix binary name/path (used by tests).
    pub fn with_nix_bin(mut self, nix_bin: impl Into<String>) -> Self {
        self.shared = self.shared.with_nix_bin(nix_bin);
        self
    }

    /// Shared adapter for tests/parity checks.
    pub fn shared(&self) -> &LocalStorePathNix {
        &self.shared
    }

    async fn register_persistent_gc_root(&self, root: &str) -> Result<String, NodError> {
        let label = format!("path-{}", ArtifactHash::of_bytes(root.as_bytes()).to_hex());
        self.shared
            .gc_roots()
            .register_link_in(&self.gc_roots_dir, &label, root, None)
            .await
            .map_err(map_error)
    }
}

fn domain_metadata(metadata: &StorePathMetadata) -> SharedMetadata {
    SharedMetadata {
        store_path: metadata.store_path.clone(),
        nar_hash: metadata.nar_hash,
        nar_size: metadata.nar_size,
        references: metadata.references.clone(),
        deriver: metadata.deriver.clone(),
        ca: metadata.ca.clone(),
        signatures: metadata.signatures.clone(),
    }
}

fn cache_metadata(metadata: SharedMetadata) -> Result<StorePathMetadata, NodError> {
    let converted = StorePathMetadata {
        store_path: metadata.store_path,
        nar_hash: metadata.nar_hash,
        nar_size: metadata.nar_size,
        references: metadata.references,
        deriver: metadata.deriver,
        ca: metadata.ca,
        signatures: metadata.signatures,
    };
    converted.validate()?;
    Ok(converted)
}

fn validate_export_manifest(
    manifest: &StorePathManifest,
    trust: &CacheTrustPolicy,
    limits: &CacheLimits,
) -> Result<(), NodError> {
    nod_domain::cache::model::validate_cache_manifest(manifest, limits)?;
    trust.verify_manifest(manifest)?;
    trust.verify_nix_signatures(manifest)?;
    Ok(())
}

#[async_trait]
impl CacheNixExportPort for LocalCacheNixExport {
    async fn query_paths(
        &self,
        root: &str,
        closure: bool,
    ) -> Result<Vec<StorePathMetadata>, NodError> {
        validate_nix_store_path(root)?;
        let entries = self
            .shared
            .collect_path_info(root, closure, None)
            .await
            .map_err(map_error)?;
        let mut out = Vec::with_capacity(entries.len());
        let mut found_root = false;
        for entry in entries {
            if entry.store_path == root {
                found_root = true;
            }
            out.push(cache_metadata(entry)?);
        }
        if !found_root {
            return Err(ArtifactError::InvalidInput(format!(
                "root `{root}` is missing from nix path-info output"
            ))
            .into());
        }
        Ok(out)
    }

    async fn export_nar(
        &self,
        metadata: &StorePathMetadata,
        destination: &Path,
        limits: &CacheLimits,
    ) -> Result<(), NodError> {
        metadata.validate()?;
        let shared = domain_metadata(metadata);
        self.shared
            .export_nar_with_metadata(&shared, destination, limits.max_nar_bytes)
            .await
            .map_err(map_error)?;
        Ok(())
    }

    async fn acquire_gc_root(&self, store_path: &str) -> Result<CacheGcRootLease, NodError> {
        let lease = self
            .shared
            .gc_roots()
            .register_export_lease(store_path)
            .await
            .map_err(map_error)?;
        let entry = lease
            .entries
            .first()
            .cloned()
            .ok_or_else(|| NodError::artifact("cache.gc_root", "empty GC root lease"))?;
        Ok(CacheGcRootLease {
            lease_id: lease
                .lease_id
                .parse::<Uuid>()
                .unwrap_or_else(|_| Uuid::new_v4()),
            store_path: store_path.to_string(),
            link_path: PathBuf::from(entry.root_link),
            acquired_at: now(),
        })
    }

    async fn release_gc_root(&self, lease: &CacheGcRootLease) -> Result<(), NodError> {
        if !lease
            .link_path
            .starts_with(self.gc_roots_dir.parent().unwrap_or(&self.gc_roots_dir))
            && !lease
                .link_path
                .starts_with(self.shared.gc_roots().leases_dir())
        {
            return Err(ArtifactError::InvalidInput(format!(
                "refusing to remove non-lease GC root {}",
                lease.link_path.display()
            ))
            .into());
        }
        let shared_lease = StorePathGcLease {
            lease_id: lease.lease_id.to_string(),
            kind: StorePathLeaseKind::Export,
            entries: vec![nod_domain::store_path::StorePathGcLeaseEntry {
                store_path: lease.store_path.clone(),
                root_link: lease.link_path.display().to_string(),
            }],
        };
        self.shared
            .gc_roots()
            .release_lease(&shared_lease)
            .await
            .map_err(map_error)
    }

    async fn cleanup_stale_gc_roots(&self) -> Result<u64, NodError> {
        self.shared
            .gc_roots()
            .cleanup_stale_leases()
            .await
            .map_err(map_error)
    }

    async fn has_store_path(&self, store_path: &str) -> Result<bool, NodError> {
        validate_nix_store_path(store_path)?;
        match self.shared.query_path_metadata(store_path).await {
            Ok(_) => Ok(true),
            Err(StorePathError::NotFound(_)) => Ok(false),
            Err(StorePathError::Path(_)) | Err(StorePathError::Invalid(_)) => Ok(false),
            Err(error) => Err(map_error(error)),
        }
    }

    async fn import_nar_manifest(
        &self,
        nar_path: &Path,
        manifest: &StorePathManifest,
        trust: &CacheTrustPolicy,
        limits: &CacheLimits,
    ) -> Result<CacheImportOutcome, NodError> {
        validate_export_manifest(manifest, trust, limits)?;
        crate::cache::nar::validate_nar_file(nar_path)?;
        ensure_disk_space(
            required_import_space(manifest.nar_size),
            self.shared.available_bytes().await.map_err(map_error)?,
        )?;
        let metadata = SharedMetadata {
            store_path: manifest.store_path.clone(),
            nar_hash: manifest.nar_hash,
            nar_size: manifest.nar_size,
            references: manifest.references.clone(),
            deriver: manifest.deriver.clone(),
            ca: manifest.ca.clone(),
            signatures: manifest.sigs.clone(),
        };
        let domain_limits = nod_domain::store_path::StorePathLimits {
            max_chunk_bytes: limits.max_chunk_bytes.min(1024 * 1024),
            max_manifest_bytes: limits.max_manifest_bytes,
            max_nar_bytes: limits.max_nar_bytes,
            max_closure_paths: limits.max_closure_paths,
            ..Default::default()
        };
        let outcome = self
            .shared
            .import_nar_metadata(nar_path, &metadata, &domain_limits)
            .await
            .map_err(map_error)?;
        let gc_root = self
            .register_persistent_gc_root(&manifest.store_path)
            .await?;
        Ok(CacheImportOutcome {
            root: manifest.store_path.clone(),
            imported_paths: vec![manifest.store_path.clone()],
            gc_root,
            already_present: outcome.already_present,
        })
    }

    async fn verify_closure_complete(
        &self,
        root: &str,
        expected_paths: &[String],
    ) -> Result<(), NodError> {
        validate_nix_store_path(root)?;
        self.shared
            .verify_closure_complete(root, expected_paths)
            .await
            .map_err(|error| match error {
                StorePathError::Closure(detail) => ArtifactError::InvalidInput(detail).into(),
                other => map_error(other),
            })
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
        self.shared.available_bytes().await.map_err(map_error)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn parses_nix_path_info_shapes_into_store_metadata() {
        let base = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base";
        let nar_hash = nod_domain::store_path::NixSha256::of_bytes(b"nar");
        let ca = format!("fixed:r:{}", nar_hash.to_narinfo());
        let root_path = nod_domain::store_path::derive_ca_store_path(
            &ca,
            "root",
            std::slice::from_ref(&base.to_string()),
            nar_hash,
        )
        .unwrap();
        let raw = serde_json::json!([
            {
                "path": base,
                "narHash": "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
                "narSize": 10,
                "references": [],
                "deriver": "unknown-deriver",
                "signatures": []
            },
            {
                "path": root_path,
                "narHash": nar_hash.to_sri(),
                "narSize": 20,
                "references": [base],
                "deriver": "unknown-deriver",
                "signatures": [],
                "ca": ca
            }
        ])
        .to_string();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("path-info.json");
        std::fs::write(&path, raw).unwrap();
        let mut parsed = Vec::new();
        crate::store_path::nix::parse_path_info_file(&path, None, |metadata| {
            parsed.push(metadata);
            Ok(())
        })
        .unwrap();
        assert_eq!(parsed.len(), 2);
        let root = parsed
            .iter()
            .find(|entry| entry.store_path == root_path)
            .unwrap();
        assert_eq!(root.nar_size, 20);
        assert_eq!(root.references, vec![base.to_string()]);
        assert_eq!(root.deriver, None);
        assert_eq!(root.ca.as_deref(), Some(ca.as_str()));
    }
}
